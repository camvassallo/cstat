//! What every scheduled ESPN caller shares: recognising a refusal, and the
//! back-off a refusal starts.
//!
//! ESPN's public site API is free and unauthenticated, and it can stop
//! answering a network at any time. From about 2026-12-03 09:30 UTC it answered
//! every Railway service with 403, the static-IP cron included, after the
//! hourly job had been sending it hundreds of game-summary requests an hour.
//! Two rules keep a refusal from turning into a permanent block:
//!
//! - **Stop at the first refusal.** A 403 or 429 is about the caller, not the
//!   request, so the next request in the same run gets the same answer. Every
//!   loop over ESPN requests stops there instead of working through the rest.
//! - **Stand down after one.** The hourly refresh and the social news job read
//!   the ledger, and while the latest ESPN step was refused within
//!   [`BACKOFF_HOURS`] they make no ESPN request at all. The nightly is not held
//!   back: one request a day is the probe that ends the back-off when ESPN
//!   answers again.
//!
//! **Do not route around a refusal** (static IPs, rotating egress, a proxy).
//! The fix is to send less, not to arrive from somewhere ESPN has not seen.

use chrono::{DateTime, Utc};
use reqwest::StatusCode;
use sqlx::PgPool;

/// Written into a step's ledger error when ESPN refused it, and what
/// [`backing_off`] looks for.
pub const REFUSED: &str = "ESPN refused the request";

/// How long after a refusal the hourly and social jobs leave ESPN alone.
pub const BACKOFF_HOURS: i64 = 12;

/// The ledger steps whose requests go to ESPN, scheduled ones only.
pub const STEPS: [&str; 5] = [
    "broadcasts",
    "espn_lines",
    "hourly_broadcasts",
    "hourly_espn_lines",
    "social_news",
];

/// Is this status ESPN refusing the caller rather than failing a request?
pub fn is_refusal_status(status: StatusCode) -> bool {
    status == StatusCode::FORBIDDEN || status == StatusCode::TOO_MANY_REQUESTS
}

/// Is this error, anywhere in its chain, ESPN refusing the caller?
pub fn is_refusal(e: &anyhow::Error) -> bool {
    e.chain().any(|c| {
        c.downcast_ref::<reqwest::Error>()
            .and_then(reqwest::Error::status)
            .is_some_and(is_refusal_status)
    })
}

/// The same for a bare request error.
pub fn is_refused(e: &reqwest::Error) -> bool {
    e.status().is_some_and(is_refusal_status)
}

/// When the back-off started, if one is in force: the latest ESPN step that
/// ran (skipped ones say nothing about ESPN) was refused within
/// [`BACKOFF_HOURS`]. A later step that got through ends it.
pub async fn backing_off(pool: &PgPool) -> Result<Option<DateTime<Utc>>, sqlx::Error> {
    let latest: Option<(DateTime<Utc>, Option<String>)> = sqlx::query_as(
        "SELECT started_at, error FROM ingest_runs \
         WHERE step = ANY($1) AND status <> 'skipped' \
         ORDER BY started_at DESC LIMIT 1",
    )
    .bind(&STEPS[..])
    .fetch_optional(pool)
    .await?;
    Ok(latest.and_then(|(at, error)| {
        let refused = error.is_some_and(|e| e.contains(REFUSED));
        (refused && Utc::now() - at < chrono::Duration::hours(BACKOFF_HOURS)).then_some(at)
    }))
}

/// The ledger reason for a step skipped under a back-off.
pub fn backoff_reason(since: DateTime<Utc>) -> String {
    format!(
        "backing off ESPN: {REFUSED} at {}; the next try is after {}",
        since.format("%Y-%m-%d %H:%M UTC"),
        (since + chrono::Duration::hours(BACKOFF_HOURS)).format("%Y-%m-%d %H:%M UTC"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_403_and_429_are_refusals() {
        assert!(is_refusal_status(StatusCode::FORBIDDEN));
        assert!(is_refusal_status(StatusCode::TOO_MANY_REQUESTS));
        assert!(!is_refusal_status(StatusCode::NOT_FOUND));
        assert!(!is_refusal_status(StatusCode::INTERNAL_SERVER_ERROR));
    }

    #[test]
    fn the_reason_carries_the_marker() {
        let at = DateTime::parse_from_rfc3339("2026-12-03T09:33:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let r = backoff_reason(at);
        assert!(r.contains(REFUSED), "{r}");
        assert!(r.contains("2026-12-03 21:33 UTC"), "{r}");
    }
}
