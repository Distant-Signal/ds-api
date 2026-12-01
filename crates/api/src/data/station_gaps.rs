//! The labelled gaps of a live LDBWS board (DS-638): whether its sample was
//! fetched with a reduced `numRows` (`station_samples.truncated_to`) and
//! whether the station's fetches are now failing
//! (`station_sample_failures`). Both are data next to the last good board,
//! never a reason to hide it. The reading is ds-core's
//! [`ds_store::samples::station_board_gaps_on`]; this wraps it for a board
//! that is one or several stations' samples.
//!
//! **Tolerant.** The table and the column arrive with the `ds-migrate` pin
//! that follows ds-core v0.22.0, which production does not have yet. A read
//! that fails (Postgres `undefined_table` 42P01 or `undefined_column`
//! 42703 for those, anything else too) is "no gap information": the board
//! is served as it was, and the failure is logged at most once a minute.

use std::sync::atomic::{AtomicI64, Ordering};

use chrono::{DateTime, SecondsFormat, Utc};
use serde::Serialize;
use sqlx::PgPool;

/// The gaps of one board, merged across the stations it is made of.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BoardGaps {
    /// The smallest `numRows` any member's sample was fetched with.
    pub truncated_to: Option<u16>,
    /// The longest-running failed run among the members.
    pub failure: Option<FetchFailure>,
}

/// A station's current failed run (ds-core's `StationFetchFailureState`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchFailure {
    pub first_failed_at: DateTime<Utc>,
    pub last_failed_at: DateTime<Utc>,
    pub consecutive_failures: u32,
    pub reason: common::StationFetchFailure,
}

/// [`FetchFailure`] as served: `fetchFailure` on the departures envelope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
pub struct FetchFailureJson {
    /// When the current run of failed fetches began, RFC 3339.
    pub first_failed_at: String,
    /// The latest failed fetch, RFC 3339.
    pub last_failed_at: String,
    /// Failed fetches in a row since the last good board.
    pub consecutive_failures: u32,
    /// Why the latest fetch failed: `network`, `timeout`, `rate_limited`,
    /// `upstream_error` or `other`. A client must tolerate a word it does
    /// not know.
    pub reason: String,
}

impl BoardGaps {
    pub fn is_empty(&self) -> bool {
        self.truncated_to.is_none() && self.failure.is_none()
    }

    /// Merges the gaps of several stations' boards served as one: the
    /// smallest `truncated_to` and the failure that began first.
    fn from_stations(stations: Vec<ds_store::samples::StationBoardGaps>) -> Self {
        let truncated_to = stations.iter().filter_map(|s| s.truncated_to).min();
        let failure = stations
            .into_iter()
            .filter_map(|s| s.failure)
            .min_by_key(|f| f.first_failed_at)
            .map(|f| FetchFailure {
                first_failed_at: f.first_failed_at,
                last_failed_at: f.last_failed_at,
                consecutive_failures: f.consecutive_failures,
                reason: f.reason,
            });
        Self {
            truncated_to,
            failure,
        }
    }
}

impl FetchFailure {
    pub fn to_json(&self) -> FetchFailureJson {
        let at = |t: DateTime<Utc>| t.to_rfc3339_opts(SecondsFormat::Secs, true);
        FetchFailureJson {
            first_failed_at: at(self.first_failed_at),
            last_failed_at: at(self.last_failed_at),
            consecutive_failures: self.consecutive_failures,
            reason: self.reason.as_str().to_string(),
        }
    }
}

/// The gaps of the board made of `members`' samples, in one query. Never
/// fails: a missing table or column, or any other error, is no gaps (and a
/// warning).
pub async fn board_gaps(pool: &PgPool, members: &[String]) -> BoardGaps {
    let result = async {
        let mut conn = pool.acquire().await?;
        ds_store::samples::station_board_gaps_on(&mut conn, members).await
    }
    .await;
    match result {
        Ok(stations) => BoardGaps::from_stations(stations),
        Err(error) => {
            warn_unavailable(&error);
            BoardGaps::default()
        }
    }
}

/// Whether `error` is Postgres's `undefined_table` (42P01) or
/// `undefined_column` (42703): the migration is not applied yet.
fn is_not_migrated(error: &sqlx::Error) -> bool {
    error
        .as_database_error()
        .and_then(sqlx::error::DatabaseError::code)
        .is_some_and(|code| code == "42703" || code == "42P01")
}

/// Seconds since the epoch of the last warning (0: none yet).
static LAST_WARNED: AtomicI64 = AtomicI64::new(0);
const WARN_EVERY_SECS: i64 = 60;

fn warn_unavailable(error: &sqlx::Error) {
    let now = Utc::now().timestamp();
    let last = LAST_WARNED.load(Ordering::Relaxed);
    if now - last < WARN_EVERY_SECS
        || LAST_WARNED
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_err()
    {
        return;
    }
    if is_not_migrated(error) {
        tracing::warn!(
            "station_sample_failures or station_samples.truncated_to is not there yet: \
             serving station boards without gap labels"
        );
    } else {
        tracing::error!(error = ?error, "reading station board gaps failed: serving boards without them");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ds_store::samples::{StationBoardGaps, StationFetchFailureState};

    fn at(minute: u32) -> DateTime<Utc> {
        format!("2099-11-04T10:{minute:02}:00Z").parse().unwrap()
    }

    fn station(crs: &str, truncated_to: Option<u16>, failed_from: Option<u32>) -> StationBoardGaps {
        StationBoardGaps {
            crs: crs.to_string(),
            polled_at: Some(at(0)),
            truncated_to,
            failure: failed_from.map(|first| StationFetchFailureState {
                first_failed_at: at(first),
                last_failed_at: at(first + 5),
                consecutive_failures: 3,
                reason: common::StationFetchFailure::Timeout,
            }),
        }
    }

    #[test]
    fn no_stations_and_clean_stations_have_no_gaps() {
        assert!(BoardGaps::from_stations(Vec::new()).is_empty());
        assert!(BoardGaps::from_stations(vec![station("ZHA", None, None)]).is_empty());
    }

    #[test]
    fn members_merge_to_the_smallest_truncation_and_the_oldest_failure() {
        let gaps = BoardGaps::from_stations(vec![
            station("ZHA", Some(10), Some(8)),
            station("ZHB", Some(5), Some(3)),
            station("ZHC", None, None),
        ]);
        assert_eq!(gaps.truncated_to, Some(5));
        assert_eq!(gaps.failure.unwrap().first_failed_at, at(3));
    }

    #[test]
    fn the_failure_serves_its_words_and_rfc3339_instants() {
        let gaps = BoardGaps::from_stations(vec![station("ZHA", None, Some(3))]);
        let json = serde_json::to_value(gaps.failure.unwrap().to_json()).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "firstFailedAt": "2099-11-04T10:03:00Z",
                "lastFailedAt": "2099-11-04T10:08:00Z",
                "consecutiveFailures": 3,
                "reason": "timeout",
            })
        );
    }

    #[test]
    fn only_the_two_migration_sqlstates_are_not_migrated() {
        assert!(!is_not_migrated(&sqlx::Error::RowNotFound));
    }
}
