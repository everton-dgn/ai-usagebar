//! macOS menu bar app. The same executable also serves the private account
//! worker the app spawns for account switches, and opens the sign-in page that
//! Claude Code hands to its browser.

fn main() {
    #[cfg(target_os = "macos")]
    if let Some(code) =
        ai_usagebar::tray::open_sign_in_page().or_else(ai_usagebar::tray::run_account_worker)
    {
        std::process::exit(code);
    }
    std::process::exit(ai_usagebar::tray::run());
}
