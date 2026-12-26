//! The Chrome profiles on this Mac, and the one each account signs in with.

use std::path::Path;
use std::process::Command;

use serde_json::Value;

use super::browse;
use crate::error::Result;

/// The file in an account's own directory that names its Chrome profile, as
/// Chrome calls the profile's directory: one line, such as `Profile 6`.
const REMEMBERED: &str = ".chrome-profile";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Profile {
    /// Chrome's name for the profile's directory, which picks it when opening.
    pub dir: String,
    /// The name the person gave it, with its e-mail when two share a name.
    pub title: String,
    email: String,
}

/// Chrome's profiles, in the order that Chrome lists them. Empty without
/// Chrome.
pub(crate) fn profiles() -> Vec<Profile> {
    crate::cache::home_dir()
        .ok()
        .and_then(|home| {
            std::fs::read(home.join("Library/Application Support/Google/Chrome/Local State")).ok()
        })
        .map(|state| parse(&state))
        .unwrap_or_default()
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

/// The profile the account in `account_dir` signs in with: the one remembered
/// there, or the only one that is signed in to Google with the account's
/// `email`, or that exists at all.
pub(crate) fn profile_for<'a>(
    account_dir: &Path,
    email: Option<&str>,
    profiles: &'a [Profile],
) -> Option<&'a Profile> {
    let remembered = std::fs::read_to_string(account_dir.join(REMEMBERED)).ok();
    if let Some(dir) = remembered.as_deref().and_then(|text| text.lines().next())
        && let Some(profile) = profiles.iter().find(|profile| profile.dir == dir.trim())
    {
        return Some(profile);
    }
    if let [only] = profiles {
        return Some(only);
    }
    let email = email?.trim().to_ascii_lowercase();
    let mut same = profiles
        .iter()
        .filter(|profile| !email.is_empty() && profile.email == email);
    let profile = same.next()?;
    same.next().is_none().then_some(profile)
}

pub(crate) fn remember(account_dir: &Path, profile: &Profile) -> Result<()> {
    crate::cache::atomic_write(
        &account_dir.join(REMEMBERED),
        format!("{}\n", profile.dir).as_bytes(),
    )
}

/// Open a sign-in page in `profile`, or in the default browser without one or
/// when Chrome cannot. Whether the system took it.
pub(crate) fn open(url: &str, profile: Option<&str>) -> bool {
    let opens = |profile| {
        open_command(url, profile)
            .is_some_and(|mut command| command.status().is_ok_and(|status| status.success()))
    };
    opens(profile) || (profile.is_some() && opens(None))
}

fn open_command(url: &str, profile: Option<&str>) -> Option<Command> {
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
        let profiles = parse(STATE.as_bytes());
        let account = tempfile::tempdir().unwrap();
        let pick = |email| profile_for(account.path(), email, &profiles).map(|p| p.dir.as_str());

        assert_eq!(pick(None), None);
        assert_eq!(pick(Some("")), None);
        assert_eq!(pick(Some("nobody@home.test")), None);
        assert_eq!(pick(Some("ME@home.test ")), Some("Default"));

        remember(account.path(), &profiles[0]).unwrap();
        assert_eq!(pick(Some("me@home.test")), Some("Profile 6"));

        // One that Chrome no longer has would come back as a new profile.
        std::fs::write(account.path().join(REMEMBERED), "Profile 99\n").unwrap();
        assert_eq!(pick(Some("me@home.test")), Some("Default"));
    }

    #[test]
    fn two_profiles_with_the_same_email_are_not_guessed_between() {
        let twice = STATE.replace("b@work.test", "a@work.test");
        let profiles = parse(twice.as_bytes());
        let account = tempfile::tempdir().unwrap();
        assert_eq!(
            profile_for(account.path(), Some("a@work.test"), &profiles),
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
