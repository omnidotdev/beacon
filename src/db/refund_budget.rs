//! Refund budget repository
//!
//! Counts the gateway charges each workspace has been refunded per UTC day, so
//! refunds for unusable chat answers stop at a daily limit. Kept in the
//! gateway's database (Postgres in the cloud), so the limits hold across
//! replicas and restarts

use super::DbPool;
use crate::Result;

/// Most failed chat turns one workspace is refunded per UTC day
pub const MAX_REFUNDED_TURNS_PER_DAY: i64 = 10;

/// Most real model spend (whole US cents, never credits) one workspace is
/// refunded per UTC day, across failed turns and discarded retry answers
pub const MAX_REFUNDED_CENTS_PER_DAY: i64 = 500;

/// Repository for each workspace's daily refund budget
#[derive(Debug, Clone)]
pub struct RefundBudgetRepo {
    pool: DbPool,
}

impl RefundBudgetRepo {
    /// Create a new repository
    #[must_use]
    pub const fn new(pool: DbPool) -> Self {
        Self { pool }
    }

    /// Claim a refund of `cents` of real model spend for a workspace, for a
    /// failed turn (`failed_turn`) or a kept turn's discarded retry, on the
    /// UTC day of `now`
    ///
    /// Answers `false`, and records nothing, once the day is at either limit;
    /// the claim that crosses a limit is still granted. One atomic upsert, so
    /// concurrent turns on any replica cannot overshoot by more than that
    /// crossing claim
    ///
    /// # Errors
    ///
    /// Returns error if the database operation fails
    pub async fn claim(
        &self,
        workspace_id: &str,
        cents: i64,
        failed_turn: bool,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<bool> {
        let cents = cents.max(0);
        let turns = i64::from(failed_turn);

        let claimed = sqlx::query(
            "INSERT INTO workspace_refunds
                (workspace_id, day, refunded_cents, refunded_turns, updated_at)
             VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT (workspace_id, day) DO UPDATE SET
                refunded_cents = workspace_refunds.refunded_cents + excluded.refunded_cents,
                refunded_turns = workspace_refunds.refunded_turns + excluded.refunded_turns,
                updated_at = excluded.updated_at
             WHERE workspace_refunds.refunded_cents < $6
               AND workspace_refunds.refunded_turns < $7",
        )
        .bind(workspace_id.to_string())
        .bind(now.format("%Y-%m-%d").to_string())
        .bind(cents)
        .bind(turns)
        .bind(super::format_timestamp(now))
        .bind(MAX_REFUNDED_CENTS_PER_DAY)
        .bind(MAX_REFUNDED_TURNS_PER_DAY)
        .execute(self.pool.pool())
        .await?;

        Ok(claimed.rows_affected() > 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;

    fn at(day: &str) -> chrono::DateTime<chrono::Utc> {
        format!("{day}T12:00:00Z").parse().unwrap()
    }

    #[tokio::test]
    async fn stops_after_the_days_failed_turn_limit() {
        let repo = RefundBudgetRepo::new(db::init_memory().await.unwrap());
        let day = at("2026-11-29");

        for _ in 0..MAX_REFUNDED_TURNS_PER_DAY {
            assert!(repo.claim("ws-1", 1, true, day).await.unwrap());
        }
        assert!(!repo.claim("ws-1", 1, true, day).await.unwrap());
        // A discarded retry counts against the same day once it is spent
        assert!(!repo.claim("ws-1", 1, false, day).await.unwrap());

        // Another workspace and the next UTC day start fresh
        assert!(repo.claim("ws-2", 1, true, day).await.unwrap());
        assert!(repo.claim("ws-1", 1, true, at("2026-11-30")).await.unwrap());
    }

    #[tokio::test]
    async fn stops_once_the_days_spend_limit_is_crossed() {
        let repo = RefundBudgetRepo::new(db::init_memory().await.unwrap());
        let day = at("2026-11-29");

        assert!(repo.claim("ws-1", 300, false, day).await.unwrap());
        // The claim that crosses the limit is still granted
        assert!(repo.claim("ws-1", 300, false, day).await.unwrap());
        assert!(!repo.claim("ws-1", 1, false, day).await.unwrap());
    }

    #[tokio::test]
    async fn discarded_retries_do_not_use_up_failed_turns() {
        let repo = RefundBudgetRepo::new(db::init_memory().await.unwrap());
        let day = at("2026-11-29");

        for _ in 0..(MAX_REFUNDED_TURNS_PER_DAY * 2) {
            assert!(repo.claim("ws-1", 1, false, day).await.unwrap());
        }
        assert!(repo.claim("ws-1", 1, true, day).await.unwrap());
    }
}
