//! Pacing math: how far into its window a quota is, and how far usage is ahead
//! of or under that pace.

use chrono::{DateTime, Utc};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pacing {
    /// Integer percent of the window that has elapsed (0..=100).
    pub elapsed_pct: i32,
    /// `usage_pct - elapsed_pct` in words ("12pts ahead" / "5pts under" / "on track").
    pub point_label: String,
}

impl Pacing {
    /// Neutral pacing for windows with no `resets_at` (e.g. vendors that don't
    /// expose one).
    pub fn neutral() -> Self {
        Self {
            elapsed_pct: 0,
            point_label: "on track".into(),
        }
    }
}

/// Compute pacing for a usage window.
///
/// `usage_pct` is the vendor-reported utilization (0..=100, integer to match
/// Claude's `utilization` field). `reset` is when the window rolls over;
/// `now` is the reference time (passed in for testability). `window` is the
/// window's total duration.
pub fn calc(
    usage_pct: i32,
    reset: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
    window: chrono::Duration,
) -> Pacing {
    let Some(reset) = reset else {
        return Pacing::neutral();
    };
    if window.num_seconds() <= 0 {
        return Pacing::neutral();
    }

    let remaining = reset.signed_duration_since(now).num_seconds();
    let total = window.num_seconds();
    let mut elapsed_pct = (((total - remaining) * 100) / total) as i32;
    elapsed_pct = elapsed_pct.clamp(0, 100);

    let delta = usage_pct - elapsed_pct;
    let point_label = if delta > 0 {
        format!("{delta}pts ahead")
    } else if delta < 0 {
        format!("{}pts under", -delta)
    } else {
        "on track".to_string()
    };

    Pacing {
        elapsed_pct,
        point_label,
    }
}

/// The four severity tiers; the caller maps them to a theme color.
///
/// The variants are declared least to most severe, and the derived `Ord`
/// follows that order — so `a.max(b)` is "whichever of the two is worse", which
/// is how a row with two independent severity sources (a money tier and a
/// percentage tier) picks the one to paint with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum PaceSeverity {
    Low,
    Mid,
    High,
    Critical,
}

impl PaceSeverity {
    /// Stable lowercase token used by JSON/CSS-facing presentation layers.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Mid => "mid",
            Self::High => "high",
            Self::Critical => "critical",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn at(h: u32, m: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 5, 23, h, m, 0).unwrap()
    }

    const FIVE_H: chrono::Duration = chrono::Duration::hours(5);

    #[test]
    fn missing_reset_returns_neutral() {
        let p = calc(50, None, at(12, 0), FIVE_H);
        assert_eq!(p, Pacing::neutral());
    }

    #[test]
    fn zero_window_returns_neutral() {
        let p = calc(50, Some(at(12, 0)), at(12, 0), chrono::Duration::zero());
        assert_eq!(p, Pacing::neutral());
    }

    #[test]
    fn elapsed_clamps_to_zero_when_future_reset_beyond_window() {
        // Reset is 6h away but window is 5h → "remaining > total" → negative
        // elapsed → clamped to 0.
        let now = at(12, 0);
        let reset = now + chrono::Duration::hours(6);
        let p = calc(10, Some(reset), now, FIVE_H);
        assert_eq!(p.elapsed_pct, 0);
    }

    #[test]
    fn elapsed_clamps_to_hundred_when_past_reset() {
        let now = at(12, 0);
        let reset = now - chrono::Duration::hours(1);
        let p = calc(50, Some(reset), now, FIVE_H);
        assert_eq!(p.elapsed_pct, 100);
    }

    #[test]
    fn perfectly_even_pacing_is_on_track() {
        // 50% elapsed, 50% usage.
        let now = at(12, 0);
        let reset = now + chrono::Duration::minutes(150); // 2.5h remain of 5h
        let p = calc(50, Some(reset), now, FIVE_H);
        assert_eq!(p.elapsed_pct, 50);
        assert_eq!(p.point_label, "on track");
    }

    #[test]
    fn usage_above_the_elapsed_share_is_ahead() {
        // 50% elapsed, 70% usage.
        let now = at(12, 0);
        let reset = now + chrono::Duration::minutes(150);
        let p = calc(70, Some(reset), now, FIVE_H);
        assert_eq!(p.point_label, "20pts ahead");
    }

    #[test]
    fn usage_below_the_elapsed_share_is_under() {
        // 50% elapsed, 30% usage.
        let now = at(12, 0);
        let reset = now + chrono::Duration::minutes(150);
        let p = calc(30, Some(reset), now, FIVE_H);
        assert_eq!(p.point_label, "20pts under");
    }

    #[test]
    fn a_small_lead_is_not_rounded_to_on_track() {
        // 50% elapsed, 52% usage.
        let now = at(12, 0);
        let reset = now + chrono::Duration::minutes(150);
        let p = calc(52, Some(reset), now, FIVE_H);
        assert_eq!(p.point_label, "2pts ahead");
    }

    #[test]
    fn a_window_that_just_opened_still_reports_the_lead() {
        let now = at(12, 0);
        let reset = now + FIVE_H; // full window remains
        let p = calc(20, Some(reset), now, FIVE_H);
        assert_eq!(p.elapsed_pct, 0);
        assert_eq!(p.point_label, "20pts ahead");
    }

    #[test]
    fn the_first_percent_of_the_window_is_not_rounded_away() {
        // 297 of 300 minutes remain.
        let now = at(12, 0);
        let reset = now + chrono::Duration::minutes(297);
        let p = calc(60, Some(reset), now, FIVE_H);
        assert_eq!(p.elapsed_pct, 1);
        assert_eq!(p.point_label, "59pts ahead");
    }

    #[test]
    fn severity_tokens_are_stable_for_external_presenters() {
        assert_eq!(PaceSeverity::Low.as_str(), "low");
        assert_eq!(PaceSeverity::Mid.as_str(), "mid");
        assert_eq!(PaceSeverity::High.as_str(), "high");
        assert_eq!(PaceSeverity::Critical.as_str(), "critical");
    }

    #[test]
    fn neutral_constructor_matches_default_state() {
        let n = Pacing::neutral();
        assert_eq!(n.elapsed_pct, 0);
        assert_eq!(n.point_label, "on track");
    }
}
