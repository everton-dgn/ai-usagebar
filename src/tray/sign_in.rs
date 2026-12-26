//! Signing an account in again.
//!
//! The provider's own CLI runs the sign-in and makes the session. This app
//! only says where the account keeps it and opens the page in the Chrome
//! profile that the account uses, so it never sees a password.

use std::ffi::{OsStr, OsString};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, mpsc};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::chrome::{self, Profile, Profiles};
use crate::anthropic::creds::CredsTarget;
use crate::config::Config;
use crate::core::accounts::Provider;
use crate::error::{AccountFailure, AppError};

/// How long the person has to finish in the browser.
const PATIENCE: Duration = Duration::from_secs(10 * 60);
const SHELL_PATIENCE: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(100);

/// Set for the copy of this app that Claude Code starts as its browser. Holds
/// the Chrome profile, empty for the default browser.
const BROWSER_PROFILE: &str = "AI_USAGEBAR_SIGN_IN_PROFILE";

/// Codex always listens on the same local port for the end of a sign-in.
static CODEX_PORT: Mutex<()> = Mutex::new(());

/// Why a sign-in did not end in a session. `Canceled` is this app's doing and
/// is not shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Failure {
    Canceled,
    MissingClaudeCode,
    MissingCodex,
    NotStarted,
    NoBrowser,
    NotFinished,
    TimedOut,
    WrongAccount,
    NotSaved,
}

impl Failure {
    pub(crate) fn message(self) -> &'static str {
        match self {
            Self::Canceled => "",
            Self::MissingClaudeCode => "Claude Code wasn't found on this Mac.",
            Self::MissingCodex => "Codex wasn't found on this Mac.",
            Self::NotStarted => "Couldn't start the sign-in.",
            Self::NoBrowser => "Couldn't open the browser.",
            Self::NotFinished => "The sign-in didn't finish.",
            Self::TimedOut => "The sign-in took too long.",
            Self::WrongAccount => {
                "That was another account. Try again in this one's Chrome profile."
            }
            Self::NotSaved => "Couldn't save the new session.",
        }
    }

    /// Whether the person may be left waiting: no page opened, or it said that
    /// all went well. One who gave up knows.
    pub(crate) fn needs_telling(self) -> bool {
        !matches!(self, Self::Canceled | Self::TimedOut)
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
    /// The account's own directory, even while its login is in the default
    /// slot. It remembers the Chrome profile.
    dir: PathBuf,
}

/// The account behind the report entry `id`, when its CLI can sign it in.
fn account(config: &Config, id: &str) -> Option<Account> {
    let (vendor, label) = match id.split_once('@') {
        Some((vendor, label)) => (vendor, Some(label)),
        None => (id, None),
    };
    let provider = Provider::from_vendor(vendor)?;
    let dir = match (provider, label) {
        (Provider::ClaudeCli, Some(label)) => config.anthropic.account(label).ok()?.config_dir(),
        // Claude Code never writes to a file chosen in the configuration.
        (Provider::ClaudeCli, None) if config.anthropic.credentials_path.is_some() => return None,
        (Provider::ClaudeCli, None) => parent(&crate::anthropic::creds::default_path().ok()?)?,
        (Provider::Codex, label) => parent(&config.openai.resolve_auth_path(label).ok()?)?,
    };
    Some(Account {
        provider,
        label: label.map(str::to_owned),
        dir,
    })
}

/// The report entries that this app can sign in.
pub(crate) fn entry_ids(config: &Config) -> std::collections::BTreeSet<String> {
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
        .filter(|id| account(config, id).is_some())
        .collect()
}

fn parent(path: &Path) -> Option<PathBuf> {
    path.parent().map(Path::to_path_buf)
}

/// Chrome's profiles, and the one that the account of the entry `id` signs in
/// with.
pub(crate) fn profiles(id: &str, email: Option<&str>) -> (Profiles, Option<Profile>) {
    let profiles = chrome::profiles();
    let used = Config::load()
        .ok()
        .and_then(|config| account(&config, id))
        .and_then(|account| chrome::profile_for(&account.dir, email, &profiles));
    (profiles, used)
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
        Page::Known | Page::Ask => chrome::profile_for(&account.dir, email, &profiles),
        Page::DefaultBrowser => None,
    };
    if *page != Page::DefaultBrowser && profiles.needs_pick(profile.as_ref()) {
        return Ok(Outcome::PickProfile(profiles));
    }
    let dir = profile.as_ref().map(|profile| profile.dir.as_str());
    sign_in(&config, &account, dir, canceled)?;
    if let Some(profile) = profile.filter(|_| matches!(page, Page::Picked(_))) {
        // Without it the next sign-in asks again.
        let _ = chrome::remember(&account.dir, &profile);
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
            let _port = CODEX_PORT.lock().unwrap_or_else(|held| held.into_inner());
            let login = codex(
                &cli,
                &path,
                |url| chrome::open(url, profile),
                canceled,
                PATIENCE,
            )?;
            crate::openai::account::store_sign_in(&config.openai, account.label.as_deref(), &login)
                .map_err(|error| match error {
                    AppError::Account {
                        kind: AccountFailure::WrongAccount,
                        ..
                    } => Failure::WrongAccount,
                    _ => Failure::NotSaved,
                })
        }
    }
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
    let mut child = Group::spawn(&mut command).ok_or(Failure::NotStarted)?;
    match child.wait(canceled, Instant::now() + patience)? {
        status if status.success() => Ok(()),
        _ => Err(Failure::NotFinished),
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
    open: impl Fn(&str) -> bool,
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
    let mut child = Group::spawn(&mut command).ok_or(Failure::NotStarted)?;
    let mut stdin = child.0.stdin.take().ok_or(Failure::NotStarted)?;
    let stdout = child.0.stdout.take().ok_or(Failure::NotStarted)?;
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
    if !open(page) {
        return Err(Failure::NoBrowser);
    }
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
    Some(i32::from(!chrome::open(url, profile)))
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
    let mut child = Group::spawn(&mut command)?;
    child.wait(canceled, Instant::now() + patience).ok()?;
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

/// A process and whatever it starts: an installed CLI is often a script that
/// runs the real one. All of it ends with this value.
struct Group(Child);

impl Group {
    fn spawn(command: &mut Command) -> Option<Self> {
        command
            .stderr(Stdio::null())
            .current_dir(std::env::temp_dir())
            .process_group(0)
            .spawn()
            .ok()
            .map(Self)
    }

    fn wait(&mut self, canceled: &AtomicBool, deadline: Instant) -> Result<ExitStatus, Failure> {
        loop {
            if let Ok(Some(status)) = self.0.try_wait() {
                return Ok(status);
            }
            if canceled.load(Ordering::Relaxed) {
                return Err(Failure::Canceled);
            }
            if Instant::now() >= deadline {
                return Err(Failure::TimedOut);
            }
            std::thread::sleep(POLL);
        }
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(Some(_))) {
            return;
        }
        if let Some(group) = rustix::process::Pid::from_raw(self.0.id().cast_signed()) {
            let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
        }
        let _ = self.0.wait();
    }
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
            [[openai.accounts]]
            label = "home"
            codex_auth_path = "/codex-home/auth.json"
            "#,
        )
        .unwrap();
        let ids: Vec<String> = entry_ids(&config).into_iter().collect();
        assert_eq!(
            ids,
            ["anthropic", "anthropic@work", "openai", "openai@home"]
        );
        assert_eq!(
            account(&config, "anthropic@work").unwrap().dir,
            Path::new("/accounts/work")
        );
        assert_eq!(
            account(&config, "openai@home").unwrap().dir,
            Path::new("/codex-home")
        );
        for id in ["", "zai", "anthropic@gone", "openai@gone", "anthropic@"] {
            assert_eq!(account(&config, id), None, "{id}");
        }
        config.anthropic.credentials_path = Some("/chosen/credentials.json".into());
        assert_eq!(account(&config, "anthropic"), None);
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
        let open = |url: &str| {
            pages.borrow_mut().push(url.to_owned());
            true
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
        let ends = |name: &str, body: String, opens: bool| {
            let cli = script(dir.path(), name, &body);
            codex(&cli, system_path(), |_| opens, &going(), SOON).unwrap_err()
        };
        let completed = |success: bool| {
            format!(
                "{CODEX}\necho '{{\"method\":\"account/login/completed\",\
                 \"params\":{{\"success\":{success}}}}}'\nexec sleep 60\n"
            )
        };
        assert_eq!(ends("gone", "exit 0\n".into(), true), Failure::NotStarted);
        assert_eq!(ends("shut", completed(true), false), Failure::NoBrowser);
        assert_eq!(
            ends("refused", completed(false), true),
            Failure::NotFinished
        );
        assert_eq!(ends("quit", CODEX.into(), true), Failure::NotFinished);
        assert_eq!(ends("unsaved", completed(true), true), Failure::NotSaved);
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
            "[ \"$1\" = -ilc ] || exit 1\necho welcome\nPATH=/own/bin:$PATH\nexport PATH\neval \"$2\"\n",
        );
        let path = shell_path(&shell, &going(), SOON).unwrap();
        assert!(path.to_str().unwrap().starts_with("/own/bin:"), "{path:?}");
        let silent = script(dir.path(), "silent", "exit 0\n");
        assert_eq!(shell_path(&silent, &going(), SOON), None);

        let path = std::env::join_paths([Path::new("/own/bin"), dir.path()]).unwrap();
        assert_eq!(find("shell", &path), Some(shell));
        std::fs::write(dir.path().join("notes"), "").unwrap();
        assert_eq!(find("notes", &path), None);
        assert_eq!(find("codex", &path), None);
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
            Failure::NotStarted,
            Failure::NoBrowser,
            Failure::NotFinished,
            Failure::TimedOut,
            Failure::WrongAccount,
            Failure::NotSaved,
        ] {
            let key = format!("\n  \"{}\": \"", failure.message());
            assert!(i18n.contains(&key), "{failure:?}");
        }
    }
}
