//! History of each account's quota: how much of each rate-limit window was
//! used, as the provider reported it, kept so usage before a reset can be
//! looked up afterwards and so the pool starts from the last readings after a
//! restart.

use crate::error::AppError;
use crate::proxy::account_pool::QuotaWindow;

use super::super::{lock_conn, Database};

/// Readings older than this are pruned whenever a new one is recorded.
const KEEP_DAYS: i64 = 90;

impl Database {
    /// Records one window's reading. `limit_name` is `None` for an
    /// account-wide window; times are Unix seconds.
    pub fn record_quota_reading(
        &self,
        provider_id: &str,
        limit_name: Option<&str>,
        window_minutes: i64,
        used_percent: f64,
        reset_at: Option<i64>,
        observed_at: i64,
    ) -> Result<(), AppError> {
        let conn = lock_conn!(self.conn);
        conn.execute(
            "INSERT INTO quota_readings
             (provider_id, limit_name, window_minutes, used_percent, reset_at, observed_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            rusqlite::params![
                provider_id,
                limit_name,
                window_minutes,
                used_percent,
                reset_at,
                observed_at
            ],
        )
        .map_err(|e| AppError::Database(e.to_string()))?;
        conn.execute(
            "DELETE FROM quota_readings WHERE observed_at < ?1",
            [observed_at - KEEP_DAYS * 86_400],
        )
        .map_err(|e| AppError::Database(e.to_string()))?;
        Ok(())
    }

    /// The last reading of each account's windows, for the windows whose
    /// reset is after `now` (Unix seconds): provider id, the window, and when
    /// it was read. A reading that names no reset is left out, since nothing
    /// says whether it still holds.
    pub fn last_quota_readings(
        &self,
        now: i64,
    ) -> Result<Vec<(String, QuotaWindow, i64)>, AppError> {
        let conn = lock_conn!(self.conn);
        let mut stmt = conn
            .prepare(
                "SELECT provider_id, limit_name, window_minutes, used_percent, reset_at, observed_at
                 FROM quota_readings
                 WHERE id IN (SELECT MAX(id) FROM quota_readings
                              GROUP BY provider_id, limit_name, window_minutes)
                   AND reset_at > ?1
                 ORDER BY id",
            )
            .map_err(|e| AppError::Database(e.to_string()))?;
        let rows = stmt
            .query_map([now], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    QuotaWindow {
                        limit_name: r.get(1)?,
                        window_minutes: r.get(2)?,
                        used_percent: r.get(3)?,
                        reset_at: r.get(4)?,
                    },
                    r.get::<_, i64>(5)?,
                ))
            })
            .map_err(|e| AppError::Database(e.to_string()))?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|e| AppError::Database(e.to_string()))
    }

    /// Each account-wide reading lower than the one kept before it of the same
    /// account and window length, when that earlier reading's window ends after
    /// `ending_after` (Unix seconds): provider id, the earlier reading, the
    /// lower one, and when the lower one was read. A usage reset is among them,
    /// and so is the start of each new window.
    pub fn account_wide_drops(
        &self,
        ending_after: i64,
    ) -> Result<Vec<(String, QuotaWindow, QuotaWindow, i64)>, AppError> {
        let conn = lock_conn!(self.conn);
        let mut stmt = conn
            .prepare(
                "SELECT provider_id, window_minutes, before_used, before_reset,
                        used_percent, reset_at, observed_at
                 FROM (SELECT provider_id, window_minutes, used_percent, reset_at, observed_at,
                              LAG(used_percent) OVER w AS before_used,
                              LAG(reset_at) OVER w AS before_reset
                       FROM quota_readings
                       WHERE limit_name IS NULL
                       WINDOW w AS (PARTITION BY provider_id, window_minutes ORDER BY id))
                 WHERE used_percent < before_used AND before_reset > ?1
                 ORDER BY observed_at",
            )
            .map_err(|e| AppError::Database(e.to_string()))?;
        let rows = stmt
            .query_map([ending_after], |r| {
                let window_minutes: i64 = r.get(1)?;
                Ok((
                    r.get::<_, String>(0)?,
                    QuotaWindow {
                        limit_name: None,
                        window_minutes,
                        used_percent: r.get(2)?,
                        reset_at: r.get(3)?,
                    },
                    QuotaWindow {
                        limit_name: None,
                        window_minutes,
                        used_percent: r.get(4)?,
                        reset_at: r.get(5)?,
                    },
                    r.get::<_, i64>(6)?,
                ))
            })
            .map_err(|e| AppError::Database(e.to_string()))?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|e| AppError::Database(e.to_string()))
    }
}
