//! Expiring provider accounts and API-proxy users: the list DTO behind
//! `GET /api/v1/expirations` and the payloads of the expiry events.
//!
//! The list carries names only. Provider login names, passwords, tokens
//! and URLs are credentials and never enter these types.

use serde::{Deserialize, Serialize};

/// Calendar days from `now_secs` until `expires_at`: later on the same day is `0`, the next morning is `1`.
/// `offset_at` gives the seconds east of UTC at a moment, the two can differ across a clock change.
#[must_use]
pub fn expiry_days_left(expires_at: i64, now_secs: i64, offset_at: impl Fn(i64) -> i64) -> i64 {
    let day = |secs: i64| secs.saturating_add(offset_at(secs)).div_euclid(86_400);
    day(expires_at) - day(now_secs)
}

/// Whether an account or user expires in the window of `days` around `now_secs`.
///
/// The future bound is inclusive (`now + days` still counts). An expired
/// entry stays for `days` after its expiry; older ones fall out.
#[must_use]
pub fn expiry_in_window(expires_at: i64, now_secs: i64, days: u32) -> bool {
    let window = i64::from(days).saturating_mul(86_400);
    expires_at <= now_secs.saturating_add(window) && expires_at >= now_secs.saturating_sub(window)
}

/// Which kind of account an expiration entry describes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ExpirationKind {
    Provider,
    User,
}

/// One expiring or expired account or user.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExpirationEntryDto {
    pub kind: ExpirationKind,
    /// Account name for a provider, username for a user.
    pub name: String,
    /// Input name for a provider, target name for a user.
    pub group: String,
    pub expires_at: i64,
    pub expired: bool,
}

/// The `GET /api/v1/expirations` answer. `total` counts every entry the
/// caller may see; `entries` is capped by the endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExpirationsDto {
    pub days: u32,
    pub entries: Vec<ExpirationEntryDto>,
    pub total: usize,
}

/// What happened to a user's expiry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UserExpiryState {
    Expiring,
    Expired,
}

/// A user account approaching or past its expiry date.
///
/// Mirrors [`ProviderAccountEvent`](crate::model::ProviderAccountEvent):
/// the same field names carry the same template meaning.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserExpiryEvent {
    pub state: UserExpiryState,
    pub username: String,
    /// The target the account belongs to.
    pub target: String,
    pub expires_at: i64,
    /// Human-readable summary, used as both notification title and body.
    pub message: String,
}

impl UserExpiryEvent {
    #[must_use]
    pub fn dedup_key(&self) -> String {
        let prefix = match self.state {
            UserExpiryState::Expiring => "user.expiring",
            UserExpiryState::Expired => "user.expired",
        };
        // Names may hold a colon, the length keeps two pairs apart.
        format!("{prefix}:{}:{}:{}", self.target.len(), self.target, self.username)
    }
}

/// One line of the daily summary, with the rendered date and the days left
/// a template or the built-in text needs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExpirySummaryEntry {
    pub name: String,
    pub group: String,
    pub expires_at: i64,
    /// `YYYY-MM-DD` of the expiry.
    pub date: String,
    pub days_left: i64,
    pub expired: bool,
}

/// The daily expiry summary. Providers come first, then users, each group
/// sorted by date and name. `total` counts every entry, also the ones the
/// built-in text cuts off after 50 lines.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExpirySummaryEvent {
    pub providers: Vec<ExpirySummaryEntry>,
    pub users: Vec<ExpirySummaryEntry>,
    pub total: usize,
    /// The built-in lines: providers first, then users, at most 50 lines
    /// plus an `and N more` line.
    pub message: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn days_left_counts_calendar_days() {
        // 22:13:20 UTC
        let now = 1_700_000_000;
        let utc = |_| 0;
        let east = |_| 7_200;
        assert_eq!(expiry_days_left(now, now, utc), 0);
        assert_eq!(expiry_days_left(now + 6_399, now, utc), 0, "23:59:59 is today");
        assert_eq!(expiry_days_left(now + 6_400, now, utc), 1, "midnight is tomorrow");
        assert_eq!(expiry_days_left(now + 3 * 86_400, now, utc), 3);
        assert_eq!(expiry_days_left(now - 86_400, now, utc), -1);
        // Two hours further east it is past midnight already.
        assert_eq!(expiry_days_left(now + 6_400, now, east), 0);
        assert_eq!(expiry_days_left(now - 3_600, now, east), -1);
        // The clock goes back an hour in between: 23:30 stays on its day.
        let change = now + 86_400;
        let berlin = |secs| if secs < change { 7_200 } else { 3_600 };
        assert_eq!(expiry_days_left(now + 2 * 86_400 + 1_000, now, berlin), 1);
    }

    #[test]
    fn window_bounds_are_inclusive() {
        let now = 1_700_000_000;
        let days = 7;
        let window = 7 * 86_400;
        assert!(expiry_in_window(now, now, days));
        assert!(expiry_in_window(now + window, now, days));
        assert!(!expiry_in_window(now + window + 1, now, days));
        assert!(expiry_in_window(now - window, now, days));
        assert!(!expiry_in_window(now - window - 1, now, days));
    }

    #[test]
    fn entry_serializes_without_credential_fields() {
        let entry = ExpirationEntryDto {
            kind: ExpirationKind::Provider,
            name: "root".to_string(),
            group: "input".to_string(),
            expires_at: 1_700_000_000,
            expired: false,
        };
        let json = serde_json::to_value(&entry).expect("serialize");
        assert_eq!(json["kind"], "provider");
        assert_eq!(json["name"], "root");
        assert_eq!(json["group"], "input");
        assert_eq!(json["expires_at"], 1_700_000_000_i64);
        assert_eq!(json["expired"], false);
        let object = json.as_object().expect("object");
        assert_eq!(object.len(), 5);
    }

    #[test]
    fn user_expiry_dedup_key_scopes_stage_target_and_name() {
        let event = UserExpiryEvent {
            state: UserExpiryState::Expiring,
            username: "alice".to_string(),
            target: "tv".to_string(),
            expires_at: 1_700_000_000,
            message: "x".to_string(),
        };
        assert_eq!(event.dedup_key(), "user.expiring:2:tv:alice");
        let expired = UserExpiryEvent { state: UserExpiryState::Expired, ..event };
        assert_eq!(expired.dedup_key(), "user.expired:2:tv:alice");
    }
}
