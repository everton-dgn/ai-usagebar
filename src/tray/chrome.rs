//! The Chrome profiles on this Mac, and the one each account signs in with.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

use super::browse;
use crate::error::{AppError, Result};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Profile {
    /// Chrome's name for the profile's directory, which picks it when opening.
    pub dir: String,
    /// The name the person gave it, with its e-mail when two share a name.
    pub title: String,
    email: String,
}

/// Chrome's profiles, as far as macOS lets this app know them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Profiles {
    /// In the order that Chrome lists them. Empty without Chrome.
    Listed(Vec<Profile>),
    /// macOS 27 keeps other apps out of Chrome's directory, this one, until the
    /// person allows it in System Settings. It does not ask.
    Blocked(PathBuf),
}

impl Profiles {
    fn none(&self) -> bool {
        *self == Self::Listed(Vec::new())
    }

    /// Whether a page can only open in a profile that somebody picks.
    pub(crate) fn needs_pick(&self, used: Option<&Profile>) -> bool {
        used.is_none() && !self.none()
    }

    pub(crate) fn listed(&self) -> &[Profile] {
        match self {
            Self::Listed(profiles) => profiles,
            Self::Blocked(_) => &[],
        }
    }
}

pub(crate) fn profiles() -> Profiles {
    crate::cache::home_dir().map_or(Profiles::Listed(Vec::new()), |home| {
        profiles_in(&home.join("Library/Application Support/Google/Chrome"))
    })
}

fn profiles_in(chrome: &Path) -> Profiles {
    match std::fs::read(chrome.join("Local State")) {
        Ok(state) => Profiles::Listed(parse(&state)),
        Err(error) if error.kind() == ErrorKind::PermissionDenied => {
            Profiles::Blocked(chrome.to_owned())
        }
        Err(_) => Profiles::Listed(Vec::new()),
    }
}

fn parse(state: &[u8]) -> Vec<Profile> {
    let Ok(state) = serde_json::from_slice::<Value>(state) else {
        return Vec::new();
    };
    let Some(known) = state["profile"]["info_cache"].as_object() else {
        return Vec::new();
    };
    let text =
        |value: &Value| crate::display::sanitize_untrusted_field(value.as_str().unwrap_or(""));
    let mut found: Vec<Profile> = known
        .iter()
        .filter(|(dir, _)| is_profile_dir(dir))
        .map(|(dir, info)| Profile {
            dir: dir.clone(),
            title: Some(text(&info["name"]).trim().to_owned())
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| dir.clone()),
            email: text(&info["user_name"]).trim().to_ascii_lowercase(),
        })
        .collect();
    let order = state["profile"]["profiles_order"].as_array();
    let place = |dir: &str| {
        order
            .and_then(|order| order.iter().position(|item| item.as_str() == Some(dir)))
            .unwrap_or(usize::MAX)
    };
    found.sort_by(|a, b| (place(&a.dir), &a.dir).cmp(&(place(&b.dir), &b.dir)));
    let names: Vec<String> = found.iter().map(|profile| profile.title.clone()).collect();
    for profile in &mut found {
        if !profile.email.is_empty() && names.iter().filter(|n| **n == profile.title).count() > 1 {
            profile.title = format!("{} ({})", profile.title, profile.email);
        }
    }
    found
}

/// Chrome creates a profile for any other name.
fn is_profile_dir(dir: &str) -> bool {
    dir == "Default"
        || dir
            .strip_prefix("Profile ")
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// The profile an account signs in with: the one named in its file
/// `remembered` as Chrome calls the profile's directory, in one line such as
/// `Profile 6`, or the only one that is signed in to Google with the account's
/// `email`, or that exists at all.
pub(crate) fn profile_for(
    remembered: &Path,
    email: Option<&str>,
    profiles: &Profiles,
) -> Option<Profile> {
    let remembered = std::fs::read_to_string(remembered).ok();
    let remembered = remembered
        .as_deref()
        .and_then(|text| text.lines().next())
        .map(str::trim);
    let profiles = match profiles {
        Profiles::Listed(profiles) => profiles,
        Profiles::Blocked(chrome) => {
            return remembered
                .filter(|dir| is_profile_dir(dir) && !is_gone(&chrome.join(dir)))
                .map(|dir| Profile {
                    dir: dir.to_owned(),
                    title: dir.to_owned(),
                    email: String::new(),
                });
        }
    };
    if let Some(profile) = profiles.iter().find(|p| Some(p.dir.as_str()) == remembered) {
        return Some(profile.clone());
    }
    if let [only] = profiles.as_slice() {
        return Some(only.clone());
    }
    let email = email?.trim().to_ascii_lowercase();
    let mut same = profiles
        .iter()
        .filter(|profile| !email.is_empty() && profile.email == email);
    let profile = same.next()?;
    same.next().is_none().then(|| profile.clone())
}

fn is_gone(path: &Path) -> bool {
    std::fs::metadata(path).is_err_and(|error| error.kind() == ErrorKind::NotFound)
}

/// Replaces only what [`profile_for`] could have read: an account may keep its
/// login under the very name of `file`.
pub(crate) fn remember(file: &Path, profile: &Profile) -> Result<()> {
    match std::fs::read_to_string(file) {
        Ok(text) if text.trim().lines().count() > 1 || text.contains(['{', '"']) => {
            return Err(AppError::Other("not the name of a Chrome profile".into()));
        }
        Err(error) if error.kind() != ErrorKind::NotFound => {
            return Err(AppError::io_at(file, error));
        }
        _ => {}
    }
    crate::cache::atomic_write(file, format!("{}\n", profile.dir).as_bytes())
}

/// Opens a sign-in page in `profile`, or in the default browser without one.
///
/// WHY: other processes can read `url` in the arguments. Chrome takes a profile
/// from nowhere else, and the page's address alone gives no session: the secret
/// that ends the sign-in stays in the CLI.
pub(crate) fn open_command(url: &str, profile: Option<&str>) -> Option<Command> {
    let url = browse::http_url(url).filter(|url| url.starts_with("https://"))?;
    let mut command = Command::new("/usr/bin/open");
    if let Some(profile) = profile {
        if !is_profile_dir(profile) {
            return None;
        }
        // A running Chrome ignores the arguments of a plain `open`. A second
        // instance hands them over to it and quits.
        command
            .args(["-n", "-b", "com.google.Chrome", "--args"])
            .arg(format!("--profile-directory={profile}"));
    }
    command.arg(url);
    Some(command)
}

#[cfg(test)]
mod tests {
    use super::*;

    const STATE: &str = r#"{"profile": {
        "profiles_order": ["Profile 6", "Default", "Profile 10"],
        "info_cache": {
            "Default": {"name": "Home", "user_name": "me@home.test"},
            "Profile 10": {"name": "Work", "user_name": "b@work.test"},
            "Profile 6": {"name": "Work", "user_name": "A@Work.test"},
            "Profile 7": {"name": "", "user_name": ""},
            "System Profile": {"name": "x"},
            "../Default": {"name": "x"}
        }
    }}"#;

    fn dirs(profiles: &[Profile]) -> Vec<&str> {
        profiles
            .iter()
            .map(|profile| profile.dir.as_str())
            .collect()
    }

    #[test]
    fn profiles_follow_the_order_of_chrome_and_tell_namesakes_apart() {
        let profiles = parse(STATE.as_bytes());
        assert_eq!(
            dirs(&profiles),
            ["Profile 6", "Default", "Profile 10", "Profile 7"]
        );
        let titles: Vec<&str> = profiles.iter().map(|p| p.title.as_str()).collect();
        assert_eq!(
            titles,
            [
                "Work (a@work.test)",
                "Home",
                "Work (b@work.test)",
                "Profile 7"
            ]
        );
        assert!(parse(b"").is_empty());
        assert!(parse(b"{}").is_empty());
    }

    #[test]
    fn an_account_uses_the_profile_it_remembers_before_the_one_with_its_email() {
        let listed = parse(STATE.as_bytes());
        let profiles = Profiles::Listed(listed.clone());
        let account = tempfile::tempdir().unwrap();
        let remembered = account.path().join(".chrome-profile");
        let pick = |email| profile_for(&remembered, email, &profiles).map(|p| p.dir);
        let some = |dir: &str| Some(dir.to_owned());

        assert_eq!(pick(None), None);
        assert_eq!(pick(Some("")), None);
        assert_eq!(pick(Some("nobody@home.test")), None);
        assert_eq!(pick(Some("ME@home.test ")), some("Default"));

        remember(&remembered, &listed[0]).unwrap();
        assert_eq!(pick(Some("me@home.test")), some("Profile 6"));

        // One that Chrome no longer has would come back as a new profile.
        std::fs::write(&remembered, "Profile 99\n").unwrap();
        assert_eq!(pick(Some("me@home.test")), some("Default"));
        remember(&remembered, &listed[0]).unwrap();
        assert_eq!(pick(None), some("Profile 6"));

        let login = r#"{"tokens":{}}"#;
        std::fs::write(&remembered, login).unwrap();
        remember(&remembered, &listed[0]).unwrap_err();
        assert_eq!(std::fs::read_to_string(&remembered).unwrap(), login);
    }

    #[test]
    fn an_account_still_uses_the_profile_it_remembers_when_macos_hides_them_all() {
        use std::os::unix::fs::PermissionsExt;
        let chrome = tempfile::tempdir().unwrap();
        assert!(profiles_in(chrome.path()).none());
        std::fs::create_dir(chrome.path().join("Profile 6")).unwrap();
        let state = chrome.path().join("Local State");
        std::fs::write(&state, STATE).unwrap();
        assert_eq!(profiles_in(chrome.path()).listed().len(), 4);

        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o000)).unwrap();
        let blocked = profiles_in(chrome.path());
        assert_eq!(blocked, Profiles::Blocked(chrome.path().to_owned()));
        let account = tempfile::tempdir().unwrap();
        let file = account.path().join(".chrome-profile");
        let used = |remembered: &str| {
            std::fs::write(&file, remembered).unwrap();
            let used = profile_for(&file, Some("me@home.test"), &blocked);
            (blocked.needs_pick(used.as_ref()), used.map(|p| p.dir))
        };
        assert_eq!(used("Profile 6\n"), (false, Some("Profile 6".to_owned())));
        for unusable in ["", "Profile 7\n", "../Profile 6\n", "Someone\n"] {
            assert_eq!(used(unusable), (true, None), "{unusable}");
        }
    }

    #[test]
    fn two_profiles_with_the_same_email_are_not_guessed_between() {
        let twice = STATE.replace("b@work.test", "a@work.test");
        let profiles = Profiles::Listed(parse(twice.as_bytes()));
        let account = tempfile::tempdir().unwrap();
        assert_eq!(
            profile_for(&account.path().join("none"), Some("a@work.test"), &profiles),
            None
        );
    }

    #[test]
    fn only_a_secure_page_opens_and_only_in_a_real_profile() {
        let args = |url: &str, profile: Option<&str>| {
            open_command(url, profile).map(|command| {
                command
                    .get_args()
                    .map(|arg| arg.to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
            })
        };
        let url = "https://claude.com/authorize?state=1";
        assert_eq!(args(url, None).unwrap(), [url]);
        assert_eq!(
            args(url, Some("Profile 6")).unwrap(),
            [
                "-n",
                "-b",
                "com.google.Chrome",
                "--args",
                "--profile-directory=Profile 6",
                url
            ]
        );
        assert_eq!(args("http://claude.com/", None), None);
        assert_eq!(args("--load-extension=/tmp/x", Some("Default")), None);
        assert_eq!(args(url, Some("Someone")), None);
    }
}
