//! The one list of expiring provider accounts and users, built from the
//! configuration already in memory. The dashboard endpoint and the daily
//! summary both read it; neither contacts a provider.

use shared::{
    model::{
        expiry_days_left, expiry_in_window, ExpirationEntryDto, ExpirationKind, ExpirySummaryEntry, ExpirySummaryEvent,
        ProxyUserStatus,
    },
    utils::unix_ts_to_str_with_format,
};
use std::sync::Arc;
use tuliprox_core::model::{ConfigInput, TargetUser};

/// Lines the built-in summary text carries before `and N more`.
pub const SUMMARY_MAX_LINES: usize = 50;

/// Every expiring or recently expired provider account and user in the
/// window of `days` around `now_secs`, sorted by date, then name.
///
/// Provider side: all account slots of enabled inputs, without manually
/// disabled accounts and disabled aliases. An automatically disabled root
/// counts - it may just have expired. User side: all API-proxy users
/// except the Banned, Disabled and Pending ones.
#[must_use]
pub fn build_expirations(
    inputs: &[Arc<ConfigInput>],
    users: &[TargetUser],
    now_secs: i64,
    days: u32,
) -> Vec<ExpirationEntryDto> {
    let mut entries = Vec::new();
    for input in inputs {
        // An account that expired is switched off at the next load and still counts.
        let by_expiry = |name: &str| input.disabled_by_expiry.iter().any(|expired| expired.as_ref() == name);
        if !input.enabled && !by_expiry(&input.name) {
            continue;
        }
        for slot in input.account_slots() {
            if slot.manually_disabled || (!slot.is_root && !slot.account_enabled && !by_expiry(slot.name)) {
                continue;
            }
            let Some(expires_at) = slot.exp_date else { continue };
            if !expiry_in_window(expires_at, now_secs, days) {
                continue;
            }
            entries.push(ExpirationEntryDto {
                kind: ExpirationKind::Provider,
                name: slot.name.to_string(),
                group: input.name.to_string(),
                expires_at,
                expired: expires_at <= now_secs,
            });
        }
    }
    for target_user in users {
        for credentials in &target_user.credentials {
            if matches!(
                credentials.status,
                Some(ProxyUserStatus::Banned | ProxyUserStatus::Disabled | ProxyUserStatus::Pending)
            ) {
                continue;
            }
            let Some(expires_at) = credentials.exp_date else { continue };
            if !expiry_in_window(expires_at, now_secs, days) {
                continue;
            }
            entries.push(ExpirationEntryDto {
                kind: ExpirationKind::User,
                name: credentials.username.clone(),
                group: target_user.target.clone(),
                expires_at,
                expired: expires_at <= now_secs,
            });
        }
    }
    entries.sort_by(|left, right| {
        left.expires_at
            .cmp(&right.expires_at)
            .then_with(|| left.name.cmp(&right.name))
            .then_with(|| left.group.cmp(&right.group))
            .then_with(|| kind_rank(left.kind).cmp(&kind_rank(right.kind)))
    });
    entries
}

const fn kind_rank(kind: ExpirationKind) -> u8 {
    match kind {
        ExpirationKind::Provider => 0,
        ExpirationKind::User => 1,
    }
}

/// The daily summary payload for a built list: providers first, then
/// users, with the built-in lines capped at [`SUMMARY_MAX_LINES`]. Dates are
/// local, `offset_at` gives the seconds east of UTC at a moment.
#[must_use]
pub fn build_expiry_summary(
    entries: &[ExpirationEntryDto],
    now_secs: i64,
    offset_at: impl Fn(i64) -> i64,
) -> ExpirySummaryEvent {
    let to_entry = |entry: &ExpirationEntryDto| ExpirySummaryEntry {
        name: entry.name.clone(),
        group: entry.group.clone(),
        expires_at: entry.expires_at,
        date: unix_ts_to_str_with_format(entry.expires_at.saturating_add(offset_at(entry.expires_at)), "%Y-%m-%d")
            .unwrap_or_default(),
        days_left: expiry_days_left(entry.expires_at, now_secs, &offset_at),
        expired: entry.expired,
    };
    let providers: Vec<ExpirySummaryEntry> =
        entries.iter().filter(|entry| entry.kind == ExpirationKind::Provider).map(to_entry).collect();
    let users: Vec<ExpirySummaryEntry> =
        entries.iter().filter(|entry| entry.kind == ExpirationKind::User).map(to_entry).collect();
    let total = providers.len() + users.len();

    let mut lines: Vec<String> = providers.iter().chain(users.iter()).map(summary_line).collect();
    if lines.len() > SUMMARY_MAX_LINES {
        let remaining = lines.len() - SUMMARY_MAX_LINES;
        lines.truncate(SUMMARY_MAX_LINES);
        lines.push(format!("and {remaining} more"));
    }

    ExpirySummaryEvent { providers, users, total, message: lines.join("\n") }
}

fn summary_line(entry: &ExpirySummaryEntry) -> String {
    let remaining = match entry.days_left {
        _ if entry.expired => "expired".to_string(),
        0 => "today".to_string(),
        1 => "in 1 day".to_string(),
        days => format!("in {days} days"),
    };
    format!("{} ({}): {}, {}", entry.name, entry.group, entry.date, remaining)
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared::model::AccountDisableReason;
    use std::sync::Arc;
    use tuliprox_core::model::{ConfigInput, ConfigInputAlias, ProxyUserCredentials};

    const NOW: i64 = 1_700_000_000;
    const DAY: i64 = 86_400;

    fn alias(
        name: &str,
        exp_date: Option<i64>,
        enabled: bool,
        reason: Option<AccountDisableReason>,
    ) -> ConfigInputAlias {
        ConfigInputAlias {
            id: 2,
            name: Arc::from(name),
            url: "http://provider-secret-url".to_string(),
            username: Some("provider-secret-user".to_string()),
            password: Some("provider-secret-pass".to_string()),
            priority: 0,
            max_connections: 0,
            exp_date,
            enabled,
            account_disabled_reason: reason,
            stalker: None,
        }
    }

    fn input(name: &str, exp_date: Option<i64>) -> Arc<ConfigInput> {
        Arc::new(ConfigInput {
            name: Arc::from(name),
            enabled: true,
            url: "http://provider-secret-url".to_string(),
            username: Some("provider-secret-user".to_string()),
            password: Some("provider-secret-pass".to_string()),
            exp_date,
            ..ConfigInput::default()
        })
    }

    fn user(target: &str, username: &str, exp_date: Option<i64>, status: Option<ProxyUserStatus>) -> TargetUser {
        let dto = shared::model::ProxyUserCredentialsDto {
            username: username.to_string(),
            password: "user-secret-pass".to_string(),
            token: Some("user-secret-token".to_string()),
            exp_date,
            status,
            ..shared::model::ProxyUserCredentialsDto::default()
        };
        TargetUser { target: target.to_string(), credentials: vec![Arc::new(ProxyUserCredentials::from(&dto))] }
    }

    #[test]
    fn window_bounds_are_exact() {
        let window = 7 * DAY;
        let inputs = vec![
            input("at-now", Some(NOW)),
            input("at-future-bound", Some(NOW + window)),
            input("beyond-future", Some(NOW + window + 1)),
            input("at-past-bound", Some(NOW - window)),
            input("beyond-past", Some(NOW - window - 1)),
            input("no-date", None),
        ];
        let entries = build_expirations(&inputs, &[], NOW, 7);
        let names: Vec<&str> = entries.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(names, ["at-past-bound", "at-now", "at-future-bound"]);
        assert!(entries[0].expired);
        assert!(entries[1].expired, "exactly now counts as expired");
        assert!(!entries[2].expired);
    }

    #[test]
    fn disabled_inputs_and_accounts_are_left_out() {
        let mut disabled_input = (*input("disabled-input", Some(NOW + DAY))).clone();
        disabled_input.enabled = false;

        let mut manual_root = (*input("manual-root", Some(NOW + DAY))).clone();
        manual_root.account_disabled = true;
        manual_root.account_disabled_reason = Some(AccountDisableReason::Manual);

        let mut auto_root = (*input("auto-root", Some(NOW + DAY))).clone();
        auto_root.account_disabled = true;

        let mut with_aliases = (*input("with-aliases", None)).clone();
        with_aliases.aliases = Some(vec![
            alias("alias-on", Some(NOW + 2 * DAY), true, None),
            alias("alias-off", Some(NOW + DAY), false, None),
            alias("alias-manual", Some(NOW + DAY), false, Some(AccountDisableReason::Manual)),
        ]);

        let inputs = vec![Arc::new(disabled_input), Arc::new(manual_root), Arc::new(auto_root), Arc::new(with_aliases)];
        let entries = build_expirations(&inputs, &[], NOW, 7);
        let names: Vec<&str> = entries.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(names, ["auto-root", "alias-on"]);
        assert_eq!(entries[0].group, "auto-root");
        assert_eq!(entries[1].group, "with-aliases");
        assert!(entries.iter().all(|entry| entry.kind == ExpirationKind::Provider));
    }

    #[test]
    fn accounts_switched_off_by_their_date_stay_listed() {
        let mut expired = (*input("expired", Some(NOW - DAY))).clone();
        expired.enabled = false;
        expired.disabled_by_expiry = vec![Arc::from("expired")];

        let mut switched_off = (*input("switched-off", Some(NOW - DAY))).clone();
        switched_off.enabled = false;

        let mut with_aliases = (*input("with-aliases", None)).clone();
        with_aliases.aliases = Some(vec![
            alias("alias-expired", Some(NOW - DAY / 2), false, None),
            alias("alias-off", Some(NOW - DAY / 2), false, None),
        ]);
        with_aliases.disabled_by_expiry = vec![Arc::from("alias-expired")];

        let inputs = vec![Arc::new(expired), Arc::new(switched_off), Arc::new(with_aliases)];
        let entries = build_expirations(&inputs, &[], NOW, 7);
        let names: Vec<&str> = entries.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(names, ["expired", "alias-expired"]);
        assert!(entries.iter().all(|entry| entry.expired));
    }

    #[test]
    fn user_statuses_are_filtered() {
        let users = vec![
            user("tv", "active", Some(NOW + DAY), Some(ProxyUserStatus::Active)),
            user("tv", "trial", Some(NOW + DAY), Some(ProxyUserStatus::Trial)),
            user("tv", "no-status", Some(NOW + DAY), None),
            user("tv", "expired-status", Some(NOW + DAY), Some(ProxyUserStatus::Expired)),
            user("tv", "banned", Some(NOW + DAY), Some(ProxyUserStatus::Banned)),
            user("tv", "disabled", Some(NOW + DAY), Some(ProxyUserStatus::Disabled)),
            user("tv", "pending", Some(NOW + DAY), Some(ProxyUserStatus::Pending)),
            user("tv", "no-date", None, Some(ProxyUserStatus::Active)),
        ];
        let entries = build_expirations(&[], &users, NOW, 7);
        let names: Vec<&str> = entries.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(names, ["active", "expired-status", "no-status", "trial"]);
        assert!(entries.iter().all(|entry| entry.kind == ExpirationKind::User && entry.group == "tv"));
    }

    #[test]
    fn entries_sort_by_date_then_name() {
        let inputs = vec![input("zeta", Some(NOW + DAY)), input("alpha", Some(NOW + DAY))];
        let users = vec![user("tv", "mid", Some(NOW), None)];
        let entries = build_expirations(&inputs, &users, NOW, 7);
        let names: Vec<&str> = entries.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(names, ["mid", "alpha", "zeta"]);
    }

    #[test]
    fn no_credential_reaches_the_json() {
        let inputs = vec![input("root", Some(NOW + DAY))];
        let users = vec![user("tv", "alice", Some(NOW + DAY), None)];
        let entries = build_expirations(&inputs, &users, NOW, 7);
        let json = serde_json::to_string(&entries).expect("serialize");
        for secret in [
            "provider-secret-user",
            "provider-secret-pass",
            "provider-secret-url",
            "user-secret-pass",
            "user-secret-token",
        ] {
            assert!(!json.contains(secret), "leaked {secret}: {json}");
        }
        let names: Vec<&str> = entries.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(names, ["alice", "root"]);
    }

    #[test]
    fn summary_lines_put_providers_first_and_cap_at_fifty() {
        // Already in builder order (by date, then name).
        let entries = vec![
            ExpirationEntryDto {
                kind: ExpirationKind::Provider,
                name: "old".to_string(),
                group: "input".to_string(),
                expires_at: NOW - DAY,
                expired: true,
            },
            ExpirationEntryDto {
                kind: ExpirationKind::User,
                name: "bob".to_string(),
                group: "tv".to_string(),
                expires_at: NOW + 3_600,
                expired: false,
            },
            ExpirationEntryDto {
                kind: ExpirationKind::User,
                name: "alice".to_string(),
                group: "tv".to_string(),
                expires_at: NOW + DAY,
                expired: false,
            },
            ExpirationEntryDto {
                kind: ExpirationKind::Provider,
                name: "root".to_string(),
                group: "input".to_string(),
                expires_at: NOW + 3 * DAY,
                expired: false,
            },
        ];
        let summary = build_expiry_summary(&entries, NOW, |_| 0);
        assert_eq!(summary.total, 4);
        assert_eq!(summary.providers.len(), 2);
        assert_eq!(summary.users.len(), 2);
        let lines: Vec<&str> = summary.message.lines().collect();
        assert_eq!(
            lines,
            [
                "old (input): 2023-11-13, expired",
                "root (input): 2023-11-17, in 3 days",
                "bob (tv): 2023-11-14, today",
                "alice (tv): 2023-11-15, in 1 day",
            ]
        );
        assert_eq!(summary.providers[1].days_left, 3);
        assert_eq!(summary.providers[1].date, "2023-11-17");
        assert_eq!(summary.users[0].days_left, 0);

        let east = build_expiry_summary(&entries[1..2], NOW - 3_600, |_| 7_200);
        assert_eq!(east.message, "bob (tv): 2023-11-15, in 1 day", "date and days of the local clock");

        let many: Vec<ExpirationEntryDto> = (0..51)
            .map(|index| ExpirationEntryDto {
                kind: ExpirationKind::Provider,
                name: format!("p{index:02}"),
                group: "input".to_string(),
                expires_at: NOW + DAY,
                expired: false,
            })
            .collect();
        let summary = build_expiry_summary(&many, NOW, |_| 0);
        assert_eq!(summary.total, 51);
        let lines: Vec<&str> = summary.message.lines().collect();
        assert_eq!(lines.len(), 51);
        assert_eq!(lines[50], "and 1 more");
    }
}
