//! Signing an account in again.
//!
//! The provider's own CLI runs the sign-in and makes the session. This app
//! only says where the account keeps it and opens the page in the Chrome
//! profile that the account uses, so it never sees a password.

use std::ffi::{OsStr, OsString};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::chrome::{self, Profile, Profiles};
use super::payload::{HostFacts, SignInFact, WRONG_ACCOUNT, offers_sign_in};
use super::process_group::{GaveUp, POLL, ProcessGroup};
use crate::anthropic::creds::CredsTarget;
use crate::config::Config;
use crate::core::accounts::Provider;
use crate::error::{AccountFailure, AppError};
use crate::identity::AccountEmail;

/// How long the person has to finish in the browser.
const PATIENCE: Duration = Duration::from_secs(10 * 60);
const SHELL_PATIENCE: Duration = Duration::from_secs(10);
/// How long the system has to take a page.
const BROWSER_PATIENCE: Duration = Duration::from_secs(15);
/// How long a menu may wait for the disk before it opens.
const MENU_PATIENCE: Duration = Duration::from_millis(200);

/// Ends the name of the file that names an account's Chrome profile.
const REMEMBERED: &str = ".chrome-profile";

/// Set for the copy of this app that Claude Code starts as its browser. Holds
/// the Chrome profile, empty for the default browser.
const BROWSER_PROFILE: &str = "AI_USAGEBAR_SIGN_IN_PROFILE";

/// Why a sign-in did not end in a session. `Canceled` is this app's doing and
/// is not shown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Failure {
    Canceled,
    MissingClaudeCode,
    MissingCodex,
    Switching,
    NotStarted,
    NoBrowser,
    NotFinished,
    TimedOut,
    /// The browser signed another account in: this one, when the login says.
    WrongAccount(Option<AccountEmail>),
    NotSaved,
}

impl Failure {
    pub(crate) fn message(&self) -> &'static str {
        match self {
            Self::Canceled => "",
            Self::MissingClaudeCode => "Claude Code wasn't found on this Mac.",
            Self::MissingCodex => "Codex wasn't found on this Mac.",
            Self::Switching => "The account in use is changing. Try again in a moment.",
            Self::NotStarted => "Couldn't start the sign-in.",
            Self::NoBrowser => "Couldn't open the browser.",
            Self::NotFinished => "The sign-in didn't finish.",
            Self::TimedOut => "The sign-in took too long.",
            Self::WrongAccount(_) => WRONG_ACCOUNT,
            Self::NotSaved => "Couldn't save the new session.",
        }
    }

    /// Whether the person may be left waiting: no page opened, or it said that
    /// all went well. One who gave up knows.
    pub(crate) fn needs_telling(&self) -> bool {
        !matches!(self, Self::Canceled | Self::TimedOut)
    }
}

impl From<GaveUp> for Failure {
    fn from(why: GaveUp) -> Self {
        match why {
            GaveUp::Canceled => Self::Canceled,
            GaveUp::TimedOut => Self::TimedOut,
        }
    }
}

pub(crate) enum Outcome {
    SignedIn,
    /// Nothing tells which of these the account uses.
    PickProfile(Profiles),
}

/// An account that this app can sign in.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Account {
    provider: Provider,
    label: Option<String>,
    /// Where the account's Chrome profile is remembered: beside its own login,
    /// even while that is in the default slot.
    profile_file: PathBuf,
}

/// The account behind the report entry `id`, when its CLI can sign it in.
fn account(config: &Config, id: &str) -> Option<Account> {
    account_with(config, id, || crate::anthropic::creds::default_path().ok())
}

/// `default_login` is where Claude Code keeps the login of its default slot.
fn account_with(
    config: &Config,
    id: &str,
    default_login: impl FnOnce() -> Option<PathBuf>,
) -> Option<Account> {
    let (vendor, label) = match id.split_once('@') {
        Some((vendor, label)) => (vendor, Some(label)),
        None => (id, None),
    };
    let provider = Provider::from_vendor(vendor)?;
    let profile_file = match (provider, label) {
        (Provider::ClaudeCli, Some(label)) => {
            let own = config.anthropic.account(label).ok()?.config_dir();
            own.join(REMEMBERED)
        }
        // Claude Code never writes to a file chosen in the configuration.
        (Provider::ClaudeCli, None) if config.anthropic.credentials_path.is_some() => return None,
        (Provider::ClaudeCli, None) => default_login()?.with_file_name(REMEMBERED),
        (Provider::Codex, label) => {
            let login = config.openai.resolve_auth_path(label).ok()?;
            // Two accounts may keep their logins in the same directory.
            let name = login.file_name()?.to_string_lossy();
            login.with_file_name(format!(".{name}{REMEMBERED}"))
        }
    };
    // Another account can keep its login under that very name.
    let mut logins = config.openai.accounts.iter();
    if logins.any(|other| other.codex_auth_path == profile_file) {
        return None;
    }
    Some(Account {
        provider,
        label: label.map(str::to_owned),
        profile_file,
    })
}

/// Where a click on "Sign in again" leaves `entry`. `start` begins the sign-in,
/// and runs only while the login of the entry is in its place.
pub(crate) fn after_a_click(
    entry: &Value,
    facts: &HostFacts,
    start: impl FnOnce() -> bool,
) -> SignInFact {
    if offers_sign_in(entry, facts) {
        return match start() {
            true => SignInFact::Waiting,
            false => SignInFact::Failed(Failure::NotStarted.message()),
        };
    }
    // A sign-in that began before the switch may still wait for the person.
    let id = entry["id"].as_str().unwrap_or_default();
    match facts.sign_ins.get(id) {
        Some(SignInFact::Waiting) => SignInFact::Waiting,
        _ => SignInFact::Failed(Failure::Switching.message()),
    }
}

/// The report entries that this app can sign in.
pub(crate) fn entry_ids(config: &Config) -> std::collections::BTreeSet<String> {
    entry_ids_with(config, || crate::anthropic::creds::default_path().ok())
}

fn entry_ids_with(
    config: &Config,
    default_login: impl Fn() -> Option<PathBuf>,
) -> std::collections::BTreeSet<String> {
    let claude = config.anthropic.all_accounts();
    let claude = claude.iter().map(|account| account.label.as_str());
    let codex = config.openai.accounts.iter();
    let codex = codex.map(|account| account.label.as_str());
    let named = claude
        .map(|label| format!("anthropic@{label}"))
        .chain(codex.map(|label| format!("openai@{label}")));
    ["anthropic".to_owned(), "openai".to_owned()]
        .into_iter()
        .chain(named)
        .filter(|id| account_with(config, id, &default_login).is_some())
        .collect()
}

/// Chrome's profiles, and the one that the account of the entry `id` signs in
/// with, for a menu about to open. None when the disk takes too long: signing
/// in reads them again.
pub(crate) fn profiles(id: &str, email: Option<String>) -> (Profiles, Option<Profile>) {
    let id = id.to_owned();
    let read = move || {
        let profiles = chrome::profiles();
        let used = Config::load()
            .ok()
            .and_then(|config| account(&config, &id))
            .and_then(|account| {
                chrome::profile_for(&account.profile_file, email.as_deref(), &profiles)
            });
        (profiles, used)
    };
    within(MENU_PATIENCE, read).unwrap_or((Profiles::Listed(Vec::new()), None))
}

/// What `read` finds, off this thread and if it takes no longer than `patience`.
fn within<T: Send + 'static>(
    patience: Duration,
    read: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    let (tx, found) = mpsc::channel();
    let reader = std::thread::Builder::new().name("ai-usagebar-tray-profiles".into());
    reader
        .spawn(move || {
            let _ = tx.send(read());
        })
        .ok()?;
    found.recv_timeout(patience).ok()
}

/// Where to open the page of a sign-in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Page {
    /// In the Chrome profile that the account uses.
    Known,
    /// The last one signed in to another account.
    Ask,
    Picked(String),
    DefaultBrowser,
}

/// Sign the account of the report entry `id` in. Blocks until the session is
/// saved, the person gives up or `canceled` is set.
pub(crate) fn run(
    id: &str,
    page: &Page,
    email: Option<&str>,
    canceled: &AtomicBool,
) -> Result<Outcome, Failure> {
    // A broken configuration must not send the login to a conventional place.
    let config = Config::load().map_err(|_| Failure::NotStarted)?;
    let account = account(&config, id).ok_or(Failure::NotStarted)?;
    let profiles = chrome::profiles();
    let listed = profiles.listed();
    let profile = match page {
        Page::Picked(dir) => listed.iter().find(|profile| profile.dir == *dir).cloned(),
        Page::Ask if listed.len() > 1 => None,
        Page::Known | Page::Ask => chrome::profile_for(&account.profile_file, email, &profiles),
        Page::DefaultBrowser => None,
    };
    if *page != Page::DefaultBrowser && profiles.needs_pick(profile.as_ref()) {
        return Ok(Outcome::PickProfile(profiles));
    }
    let dir = profile.as_ref().map(|profile| profile.dir.as_str());
    sign_in(&config, &account, dir, canceled)?;
    if let Some(profile) = profile.filter(|_| matches!(page, Page::Picked(_))) {
        // Without it the next sign-in asks again.
        let _ = chrome::remember(&account.profile_file, &profile);
    }
    Ok(Outcome::SignedIn)
}

fn sign_in(
    config: &Config,
    account: &Account,
    profile: Option<&str>,
    canceled: &AtomicBool,
) -> Result<(), Failure> {
    let path = search_path(canceled);
    if canceled.load(Ordering::Relaxed) {
        return Err(Failure::Canceled);
    }
    match account.provider {
        Provider::ClaudeCli => {
            let cli = find("claude", &path).ok_or(Failure::MissingClaudeCode)?;
            let config_dir = match &account.label {
                None => None,
                // Read where the app reads this account right now: the default
                // slot while it is the one in use.
                Some(label) => match config.anthropic.account_target(label) {
                    Ok((CredsTarget::Named { config_dir, .. }, _)) => Some(config_dir),
                    Ok((CredsTarget::Default(_), _)) => None,
                    _ => return Err(Failure::NotStarted),
                },
            };
            let browser = std::env::current_exe().map_err(|_| Failure::NotStarted)?;
            claude(
                &cli,
                &path,
                config_dir.as_deref(),
                &browser,
                profile,
                canceled,
                PATIENCE,
            )
        }
        Provider::Codex => {
            let cli = find("codex", &path).ok_or(Failure::MissingCodex)?;
            let open = |url: &str, deadline| {
                let page = |profile: Option<&str>| {
                    ProcessGroup::spawn(&mut chrome::open_command(url, profile)?)
                };
                open_page(page, profile, canceled, BROWSER_PATIENCE, deadline)
            };
            let login = codex(&cli, &path, open, canceled, PATIENCE)?;
            crate::openai::account::store_sign_in(&config.openai, account.label.as_deref(), &login)
                .map_err(|error| not_stored(&error, &login))
        }
    }
}

/// Why the `login` that Codex made was not kept.
fn not_stored(error: &AppError, login: &[u8]) -> Failure {
    match error {
        AppError::Account {
            kind: AccountFailure::WrongAccount,
            ..
        } => Failure::WrongAccount(
            crate::openai::account::email_of(login).and_then(|email| AccountEmail::parse(&email)),
        ),
        _ => Failure::NotSaved,
    }
}

/// Open the sign-in page in `profile`, or in the default browser without one
/// or when Chrome cannot. `start` starts what opens it, which gets `patience`
/// in each place, and never more than what is left until `deadline`.
fn open_page(
    start: impl Fn(Option<&str>) -> Option<ProcessGroup>,
    profile: Option<&str>,
    canceled: &AtomicBool,
    patience: Duration,
    deadline: Instant,
) -> Result<(), Failure> {
    let places = [profile, None];
    for place in &places[usize::from(profile.is_none())..] {
        if Instant::now() >= deadline {
            break;
        }
        let Some(opener) = start(*place) else {
            continue;
        };
        match opener.wait(canceled, deadline.min(Instant::now() + patience)) {
            Ok(true) => return Ok(()),
            Err(GaveUp::Canceled) => return Err(Failure::Canceled),
            Ok(false) | Err(GaveUp::TimedOut) => {}
        }
    }
    if Instant::now() >= deadline {
        return Err(Failure::TimedOut);
    }
    Err(Failure::NoBrowser)
}

/// Claude Code opens the page itself, with `browser`: this app again, which
/// `open_page_if_requested` answers.
fn claude(
    cli: &Path,
    path: &OsStr,
    config_dir: Option<&Path>,
    browser: &Path,
    profile: Option<&str>,
    canceled: &AtomicBool,
    patience: Duration,
) -> Result<(), Failure> {
    let mut command = claude_command(cli, path, config_dir, browser, profile);
    let cli = ProcessGroup::spawn(&mut command).ok_or(Failure::NotStarted)?;
    if cli.wait(canceled, Instant::now() + patience)? {
        Ok(())
    } else {
        Err(Failure::NotFinished)
    }
}

fn claude_command(
    cli: &Path,
    path: &OsStr,
    config_dir: Option<&Path>,
    browser: &Path,
    profile: Option<&str>,
) -> Command {
    let mut command = Command::new(cli);
    command
        .args(["auth", "login"])
        .env("PATH", path)
        .env("BROWSER", browser)
        .env(BROWSER_PROFILE, profile.unwrap_or_default())
        .env_remove("CLAUDE_CONFIG_DIR")
        .stdin(Stdio::null())
        .stdout(Stdio::null());
    if let Some(dir) = config_dir {
        command.env("CLAUDE_CONFIG_DIR", dir);
    }
    command
}

/// Codex signs in to a directory of its own, so that a login of the wrong
/// account never replaces the one it was meant for. Returns that login.
fn codex(
    cli: &Path,
    path: &OsStr,
    open: impl Fn(&str, Instant) -> Result<(), Failure>,
    canceled: &AtomicBool,
    patience: Duration,
) -> Result<Vec<u8>, Failure> {
    let deadline = Instant::now() + patience;
    let home = tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()
        .map_err(|_| Failure::NotStarted)?;
    let mut command = Command::new(cli);
    command
        .arg("app-server")
        .env("PATH", path)
        .env("CODEX_HOME", home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped());
    let mut server = ProcessGroup::spawn(&mut command).ok_or(Failure::NotStarted)?;
    let mut stdin = server.child().stdin.take().ok_or(Failure::NotStarted)?;
    let stdout = server.child().stdout.take().ok_or(Failure::NotStarted)?;
    let (tx, messages) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if let Ok(message) = serde_json::from_str::<Value>(&line)
                && tx.send(message).is_err()
            {
                return;
            }
        }
    });
    let mut send = |message: Value| {
        writeln!(stdin, "{message}")
            .and_then(|()| stdin.flush())
            .map_err(|_| Failure::NotStarted)
    };
    let next = |wanted: &dyn Fn(&Value) -> bool, gone: Failure| loop {
        if canceled.load(Ordering::Relaxed) {
            return Err(Failure::Canceled);
        }
        if Instant::now() >= deadline {
            return Err(Failure::TimedOut);
        }
        match messages.recv_timeout(POLL) {
            Ok(message) if wanted(&message) => return Ok(message),
            Ok(_) | Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => return Err(gone),
        }
    };
    send(
        json!({"id": 1, "method": "initialize", "params": {"clientInfo": {
            "name": "ai-usagebar", "title": "AI Usage", "version": env!("CARGO_PKG_VERSION"),
        }}}),
    )?;
    next(&|message| message["id"] == 1, Failure::NotStarted)?;
    send(json!({"method": "initialized"}))?;
    send(json!({"id": 2, "method": "account/login/start", "params": {"type": "chatgpt"}}))?;
    let started = next(&|message| message["id"] == 2, Failure::NotStarted)?;
    let page = started["result"]["authUrl"]
        .as_str()
        .ok_or(Failure::NotStarted)?;
    open(page, deadline)?;
    let ended = next(
        &|message| message["method"] == "account/login/completed",
        Failure::NotFinished,
    )?;
    if ended["params"]["success"] != true {
        return Err(Failure::NotFinished);
    }
    std::fs::read(home.path().join("auth.json")).map_err(|_| Failure::NotSaved)
}

/// Answer Claude Code when it starts this app as its browser. Called before
/// any GUI setup; without the variable this is a normal launch.
#[doc(hidden)]
pub fn open_page_if_requested() -> Option<i32> {
    let profile = std::env::var(BROWSER_PROFILE).ok()?;
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [url] = args.as_slice() else {
        return Some(2);
    };
    let profile = Some(profile.as_str()).filter(|profile| !profile.is_empty());
    // Nobody tells this copy that the person gave up: it ends with the CLI.
    let page = |profile: Option<&str>| {
        ProcessGroup::spawn_in_ours(&mut chrome::open_command(url, profile)?)
    };
    let (going, limit) = (AtomicBool::new(false), Instant::now() + PATIENCE);
    let opened = open_page(page, profile, &going, BROWSER_PATIENCE, limit);
    Some(i32::from(opened.is_err()))
}

/// Where the CLIs are: the `PATH` of the person's own shell, then the usual
/// places. A login item gets the system's, without the CLIs or the `node` that
/// some installs of them run on.
fn search_path(canceled: &AtomicBool) -> OsString {
    let shell = std::env::var_os("SHELL").unwrap_or_else(|| "/bin/zsh".into());
    let own = shell_path(Path::new(&shell), canceled, SHELL_PATIENCE);
    let home = crate::cache::home_dir().unwrap_or_default();
    let usual = [
        home.join(".local/bin"),
        "/opt/homebrew/bin".into(),
        "/usr/local/bin".into(),
        "/usr/bin".into(),
        "/bin".into(),
        "/usr/sbin".into(),
        "/sbin".into(),
    ];
    let mut dirs: Vec<PathBuf> = Vec::new();
    for dir in std::env::split_paths(&own.unwrap_or_default()).chain(usual) {
        if dir.is_absolute() && !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    std::env::join_paths(dirs).unwrap_or_default()
}

fn shell_path(shell: &Path, canceled: &AtomicBool, patience: Duration) -> Option<OsString> {
    let mut output = tempfile::tempfile().ok()?;
    let mut command = Command::new(shell);
    // Most people set it in the file that only an interactive shell reads.
    command
        .args(["-ilc", "/usr/bin/printenv PATH"])
        .stdin(Stdio::null())
        .stdout(output.try_clone().ok()?);
    let shell = ProcessGroup::spawn(&mut command)?;
    shell.wait(canceled, Instant::now() + patience).ok()?;
    let mut text = String::new();
    std::io::Seek::rewind(&mut output).ok()?;
    std::io::Read::read_to_string(&mut output, &mut text).ok()?;
    // Whatever the startup files print comes first.
    let path = text.lines().rfind(|line| !line.trim().is_empty())?;
    path.contains('/').then(|| path.into())
}

fn find(name: &str, path: &OsStr) -> Option<PathBuf> {
    std::env::split_paths(path)
        .map(|dir| dir.join(name))
        .find(|file| {
            std::fs::metadata(file)
                .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOON: Duration = Duration::from_secs(20);

    fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
        let file = dir.join(name);
        std::fs::write(&file, format!("#!/bin/sh\n{body}")).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o700)).unwrap();
        file
    }

    fn system_path() -> &'static OsStr {
        OsStr::new("/usr/bin:/bin")
    }

    fn going() -> AtomicBool {
        AtomicBool::new(false)
    }

    #[test]
    fn only_the_accounts_of_claude_code_and_codex_can_sign_in() {
        let mut config: Config = toml::from_str(
            r#"
            [[anthropic.accounts]]
            label = "work"
            credentials_path = "/accounts/work/.credentials.json"
            [openai]
            codex_auth_path = "/codex/auth.json"
            [[openai.accounts]]
            label = "home"
            codex_auth_path = "/codex/home.json"
            [[openai.accounts]]
            label = "work"
            codex_auth_path = "/codex/work.json"
            "#,
        )
        .unwrap();
        let default_login = || Some(PathBuf::from("/claude/.credentials.json"));
        let account = |config: &Config, id: &str| account_with(config, id, default_login);
        let ids = [
            "anthropic",
            "anthropic@work",
            "openai",
            "openai@home",
            "openai@work",
        ];
        let entries = entry_ids_with(&config, default_login);
        assert_eq!(entries.iter().collect::<Vec<_>>(), ids);
        let files = ids.map(|id| account(&config, id).unwrap().profile_file);
        assert_eq!(
            files.each_ref().map(|file| file.to_str().unwrap()),
            [
                "/claude/.chrome-profile",
                "/accounts/work/.chrome-profile",
                "/codex/.auth.json.chrome-profile",
                "/codex/.home.json.chrome-profile",
                "/codex/.work.json.chrome-profile",
            ]
        );
        for id in ["", "zai", "anthropic@gone", "openai@gone", "anthropic@"] {
            assert_eq!(account(&config, id), None, "{id}");
        }
        config.openai.accounts[1].codex_auth_path = "/codex/.home.json.chrome-profile".into();
        assert_eq!(
            account(&config, "openai@home"),
            None,
            "work's login is there"
        );
        config.anthropic.credentials_path = Some("/chosen/credentials.json".into());
        assert_eq!(account(&config, "anthropic"), None);
        assert!(!entry_ids_with(&config, default_login).contains("anthropic"));
    }

    #[test]
    fn a_page_that_chrome_does_not_take_opens_in_the_default_browser() {
        let dir = tempfile::tempdir().unwrap();
        let open_until = |name: &str, chrome: &str, profile, canceled: &_, patience, left| {
            let seen = dir.path().join(name);
            let start = |profile: Option<&str>| {
                let mut command = Command::new("/bin/sh");
                let place = profile.unwrap_or("default");
                let ending = if profile.is_some() { chrome } else { "exit 0" };
                command.args(["-c", &format!("echo {place} >> \"$0\"; {ending}")]);
                ProcessGroup::spawn(command.arg(&seen))
            };
            let deadline = Instant::now() + left;
            let ended = open_page(start, profile, canceled, patience, deadline);
            (ended, std::fs::read_to_string(&seen).unwrap_or_default())
        };
        let open = |name, chrome, profile, canceled: &_, patience| {
            open_until(name, chrome, profile, canceled, patience, SOON * 2)
        };
        let short = Duration::from_secs(1);
        for (name, chrome, profile, patience, places) in [
            ("no profile", "exit 0", None, SOON, "default\n"),
            ("taken", "exit 0", Some("Chrome"), SOON, "Chrome\n"),
            (
                "refused",
                "exit 1",
                Some("Chrome"),
                SOON,
                "Chrome\ndefault\n",
            ),
            (
                "silent",
                "sleep 60",
                Some("Chrome"),
                short,
                "Chrome\ndefault\n",
            ),
        ] {
            let opened = open(name, chrome, profile, &going(), patience);
            assert_eq!(opened, (Ok(()), places.to_owned()), "{name}");
        }
        let begun = Instant::now();
        let given_up = AtomicBool::new(true);
        let (ended, _) = open("given up", "sleep 60", Some("Chrome"), &given_up, SOON);
        assert_eq!(ended, Err(Failure::Canceled));
        assert!(begun.elapsed() < SOON);
        // The sign-in itself is over: there is no page to open anymore.
        let late = open_until("late", "sleep 60", Some("Chrome"), &going(), SOON, short);
        assert_eq!(late, (Err(Failure::TimedOut), "Chrome\n".into()));
        assert!(begun.elapsed() < SOON);
        let deadline = Instant::now() + SOON;
        let nowhere = open_page(|_| None, Some("Chrome"), &going(), SOON, deadline);
        assert_eq!(nowhere, Err(Failure::NoBrowser));
    }

    #[test]
    fn a_menu_does_not_wait_for_a_disk_that_does_not_answer() {
        assert_eq!(within(SOON, || 7), Some(7));
        let (_silent, answer) = mpsc::channel::<u8>();
        let begun = Instant::now();
        let waited = within(MENU_PATIENCE, move || answer.recv());
        assert_eq!(waited, None);
        assert!(begun.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn claude_code_signs_the_account_in_and_hands_its_page_to_this_app() {
        let dir = tempfile::tempdir().unwrap();
        let seen = dir.path().join("seen");
        let browser = script(
            dir.path(),
            "the browser",
            &format!(
                "echo \"$1|${BROWSER_PROFILE}|$#\" >> '{}'\n",
                seen.display()
            ),
        );
        let cli = script(
            dir.path(),
            "claude",
            &format!(
                "echo \"$*|${{CLAUDE_CONFIG_DIR-none}}|$PATH\" >> '{}'\n\
                 \"$BROWSER\" 'https://claude.test/authorize?a=1&b=2'\n\
                 [ \"${{CLAUDE_CONFIG_DIR-}}\" != /accounts/refused ]\n",
                seen.display()
            ),
        );
        let sign_in = |config_dir: Option<&str>, profile| {
            let config_dir = config_dir.map(Path::new);
            let path = system_path();
            claude(&cli, path, config_dir, &browser, profile, &going(), SOON)
        };
        assert_eq!(sign_in(Some("/accounts/work"), Some("Profile 6")), Ok(()));
        assert_eq!(sign_in(None, None), Ok(()));
        assert_eq!(
            std::fs::read_to_string(&seen).unwrap(),
            "auth login|/accounts/work|/usr/bin:/bin\n\
             https://claude.test/authorize?a=1&b=2|Profile 6|1\n\
             auth login|none|/usr/bin:/bin\n\
             https://claude.test/authorize?a=1&b=2||1\n"
        );
        assert_eq!(
            sign_in(Some("/accounts/refused"), None),
            Err(Failure::NotFinished)
        );
    }

    #[test]
    fn the_default_login_ignores_a_directory_that_this_app_was_started_with() {
        let given = |config_dir: Option<&str>| {
            let (cli, browser) = (Path::new("claude"), Path::new("browser"));
            let config_dir = config_dir.map(Path::new);
            claude_command(cli, system_path(), config_dir, browser, None)
                .get_envs()
                .find(|(name, _)| *name == "CLAUDE_CONFIG_DIR")
                .map(|(_, value)| value.map(OsStr::to_owned))
        };
        assert_eq!(given(None), Some(None), "the variable must be taken out");
        assert_eq!(
            given(Some("/accounts/work")),
            Some(Some("/accounts/work".into()))
        );
    }

    const CODEX: &str = r#"
        read -r start; echo 'not json'; echo '{"id":1,"result":{}}'
        read -r ready; read -r login
        case "$1$start$ready$login" in
            app-server*initialize*initialized*account/login/start*chatgpt*) ;;
            *) exit 3 ;;
        esac
        [ -z "$(ls -A "$CODEX_HOME")" ] || exit 4
        echo '{"method":"unrelated"}'
        echo '{"id":2,"result":{"type":"chatgpt","authUrl":"https://auth.test/x"}}'
    "#;

    #[test]
    fn codex_signs_in_away_from_the_account_and_hands_its_login_over() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let cli = script(
            dir.path(),
            "codex",
            &format!(
                "{CODEX}\n\
                 printf %s \"$CODEX_HOME\" > '{}'\n\
                 printf %s '{{\"tokens\":{{}}}}' > \"$CODEX_HOME/auth.json\"\n\
                 echo '{{\"method\":\"account/login/completed\",\"params\":{{\"success\":true}}}}'\n\
                 exec sleep 60\n",
                home.display()
            ),
        );
        let pages = std::cell::RefCell::new(Vec::new());
        let open = |url: &str, _| {
            pages.borrow_mut().push(url.to_owned());
            Ok(())
        };
        let login = codex(&cli, system_path(), open, &going(), SOON).unwrap();
        assert_eq!(login, br#"{"tokens":{}}"#);
        assert_eq!(*pages.borrow(), ["https://auth.test/x"]);
        let home = std::fs::read_to_string(home).unwrap();
        assert!(!Path::new(&home).exists(), "the login stayed in {home}");
    }

    #[test]
    fn a_codex_sign_in_that_goes_wrong_says_where() {
        let dir = tempfile::tempdir().unwrap();
        let ends = |name: &str, body: String, opened: Result<(), Failure>| {
            let cli = script(dir.path(), name, &body);
            codex(&cli, system_path(), |_, _| opened.clone(), &going(), SOON).unwrap_err()
        };
        let completed = |success: bool| {
            format!(
                "{CODEX}\necho '{{\"method\":\"account/login/completed\",\
                 \"params\":{{\"success\":{success}}}}}'\nexec sleep 60\n"
            )
        };
        let shut = Err(Failure::NoBrowser);
        for (name, body, opened, failure) in [
            ("gone", "exit 0\n".into(), Ok(()), Failure::NotStarted),
            ("shut", completed(true), shut, Failure::NoBrowser),
            ("refused", completed(false), Ok(()), Failure::NotFinished),
            ("quit", CODEX.into(), Ok(()), Failure::NotFinished),
            ("unsaved", completed(true), Ok(()), Failure::NotSaved),
        ] {
            assert_eq!(ends(name, body, opened), failure, "{name}");
        }
    }

    #[test]
    fn a_codex_login_of_another_account_says_whose_it_is() {
        use base64::Engine;
        let login = |claims: &str| {
            let claims = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims);
            json!({"tokens": {"id_token": format!("x.{claims}.x")}}).to_string()
        };
        let refused = |kind| AppError::Credentials("x".into()).for_account(kind);
        let wrong = refused(AccountFailure::WrongAccount);
        let named = login(r#"{"email":"other@example.test"}"#);
        assert_eq!(
            not_stored(&wrong, named.as_bytes()),
            Failure::WrongAccount(AccountEmail::parse("other@example.test"))
        );
        for unknown in [login("{}"), login(r#"{"email":"<b>@x"}"#), String::new()] {
            assert_eq!(
                not_stored(&wrong, unknown.as_bytes()),
                Failure::WrongAccount(None)
            );
        }
        let unsaved = refused(AccountFailure::StorageUnavailable);
        assert_eq!(not_stored(&unsaved, named.as_bytes()), Failure::NotSaved);
    }

    #[test]
    fn giving_up_or_running_out_of_time_ends_all_that_the_cli_started() {
        let dir = tempfile::tempdir().unwrap();
        let pid = dir.path().join("pid");
        let cli = script(
            dir.path(),
            "claude",
            &format!("sleep 60 &\necho $! > '{}'\nwait\n", pid.display()),
        );
        let sign_in = |canceled: &AtomicBool, patience| {
            let path = system_path();
            claude(
                &cli,
                path,
                None,
                Path::new("/none"),
                None,
                canceled,
                patience,
            )
        };
        let ended = || {
            let id = std::fs::read_to_string(&pid).unwrap();
            let pid = rustix::process::Pid::from_raw(id.trim().parse().unwrap()).unwrap();
            let limit = Instant::now() + SOON;
            while rustix::process::test_kill_process(pid).is_ok() {
                assert!(Instant::now() < limit, "{id} still runs");
                std::thread::sleep(Duration::from_millis(10));
            }
            std::fs::remove_file(dir.path().join("pid")).unwrap();
        };
        let canceled = going();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                while std::fs::read_to_string(&pid).map_or(true, |id| !id.ends_with('\n')) {
                    std::thread::sleep(Duration::from_millis(10));
                }
                canceled.store(true, Ordering::Relaxed);
            });
            assert_eq!(sign_in(&canceled, SOON), Err(Failure::Canceled));
        });
        ended();
        let late = sign_in(&going(), Duration::from_secs(1));
        assert_eq!(late, Err(Failure::TimedOut));
        ended();
    }

    #[test]
    fn the_clis_are_looked_for_where_the_shell_of_the_person_finds_them() {
        let dir = tempfile::tempdir().unwrap();
        let shell = script(
            dir.path(),
            "shell",
            "[ \"$1\" = -ilc ] || exit 1\necho welcome\nPATH=/shell/bin:/usr/bin:/bin\nexport PATH\neval \"$2\"\n",
        );
        let path = shell_path(&shell, &going(), SOON).unwrap();
        assert_eq!(path, "/shell/bin:/usr/bin:/bin");
        let silent = script(dir.path(), "silent", "exit 0\n");
        assert_eq!(shell_path(&silent, &going(), SOON), None);

        let path = std::env::join_paths([&dir.path().join("none"), dir.path()]).unwrap();
        assert_eq!(find("shell", &path), Some(shell));
        std::fs::write(dir.path().join("notes"), "").unwrap();
        assert_eq!(find("notes", &path), None);
        assert_eq!(find("codex", &path), None);
    }

    #[test]
    fn a_click_during_a_switch_begins_nothing() {
        let mut host = HostFacts::default();
        host.sign_in_ids.insert("anthropic".into());
        let read = |host: &HostFacts| {
            let report = r#"{"entries":[{"id":"anthropic","error":"HTTP 401: x"}]}"#;
            crate::tray::payload::wrap_report(report, host, 0, None)["entries"][0].clone()
        };
        let refused = SignInFact::Failed(Failure::Switching.message());
        let began = || -> bool { panic!("it began") };
        let before = read(&host);
        assert_eq!(after_a_click(&before, &host, || true), SignInFact::Waiting);
        let not_started = SignInFact::Failed(Failure::NotStarted.message());
        assert_eq!(after_a_click(&before, &host, || false), not_started);

        host.begin_switch("anthropic", "work");
        assert_eq!(after_a_click(&read(&host), &host, began), refused);
        host.end_switch("anthropic", "");
        assert_eq!(after_a_click(&before, &host, began), refused);
        // The page of a sign-in that goes on is still open in the browser.
        host.sign_ins
            .insert("anthropic".into(), SignInFact::Waiting);
        assert_eq!(after_a_click(&before, &host, began), SignInFact::Waiting);
        assert_eq!(
            after_a_click(&read(&host), &host, || true),
            SignInFact::Waiting
        );
    }

    #[test]
    fn the_popover_translates_every_failure() {
        let i18n = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/frontend/src/lib/i18n.tsx"
        ))
        .expect("i18n.tsx");
        for failure in [
            Failure::MissingClaudeCode,
            Failure::MissingCodex,
            Failure::Switching,
            Failure::NotStarted,
            Failure::NoBrowser,
            Failure::NotFinished,
            Failure::TimedOut,
            Failure::WrongAccount(None),
            Failure::NotSaved,
        ] {
            let key = format!("\n  \"{}\": \"", failure.message());
            assert!(i18n.contains(&key), "{failure:?}");
        }
    }
}
