//! Refunds for gateway charges a chat turn could not use
//!
//! The Synapse gateway charges every managed model call it serves, and names
//! each charge in the `x-synapse-charge-id` response header. A turn that asks
//! the model once more after a blank or broken answer did not use the first
//! answer, and a turn that ends without a usable answer (or breaks off on a
//! fault) used none of its calls, so those charges are reversed in full
//! through Aether. A refusal, a reply cut off at the length limit (delivered
//! with a note), a billing refusal, and a turn the user stopped keep their
//! charges.
//!
//! Every refund is real model spend the provider still bills, so refunds are
//! capped by a daily per-workspace budget ([`crate::db::refund_budget`]), held
//! in the gateway's database so it applies across replicas and restarts. A
//! refund the budget withholds, or that fails, is logged with its charge ids
//! and never fails the turn; the charge stands and can be reversed later by
//! its id.

use std::time::Duration;

use secrecy::{ExposeSecret, SecretString};
use tokio_util::task::TaskTracker;

use super::BEACON_APP_ID;
use crate::db::RefundBudgetRepo;
use crate::providers::provisioner::BillingEntity;

/// Waits between tries of a reversal Aether cannot find yet: a charge exists
/// only once the gateway settles its call, which can trail the response by a
/// moment. About ten seconds in all
const RETRY_DELAYS: [Duration; 3] = [
    Duration::from_secs(1),
    Duration::from_secs(3),
    Duration::from_secs(6),
];

/// Why a turn's charges are refunded
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefundReason {
    /// The turn ended without a usable answer, or broke off on a fault
    AnswerFailed,
    /// The turn asked once more, and the first answer was discarded
    AnswerRetried,
}

impl RefundReason {
    /// The reason Aether records on the reversal
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AnswerFailed => "answer_failed",
            Self::AnswerRetried => "answer_retried",
        }
    }

    /// Whether this refund counts as a failed turn against the daily budget
    #[must_use]
    pub const fn failed_turn(self) -> bool {
        matches!(self, Self::AnswerFailed)
    }
}

/// One model call's gateway charges and real spend
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChargedCall {
    /// Charge ids the gateway named for the call (none for unmetered calls)
    pub charge_ids: Vec<String>,
    /// Real model spend, in whole US cents rounded up, from the local price
    /// estimate. Only sizes the refund budget, never a charge
    pub real_cents: i64,
}

/// Whole US cents, rounded up, for a spend estimate in US dollars
#[must_use]
#[allow(clippy::cast_possible_truncation)]
pub fn whole_cents(usd: f64) -> i64 {
    if usd.is_finite() && usd > 0.0 {
        (usd * 100.0).ceil() as i64
    } else {
        0
    }
}

/// What Aether answered for one reversal
#[derive(Debug, Clone, PartialEq, Eq)]
enum Reversal {
    /// Refunded (now or by an earlier try of the same charge)
    Reversed,
    /// No settled charge with this id, yet or at all
    NotFound,
    /// Aether refused the reversal; trying again will not change that
    Refused(String),
    /// Aether could not be reached or failed; worth another try
    Unavailable(String),
}

/// Reverses unused gateway charges through Aether, within the daily budget
#[derive(Clone)]
pub struct ChargeRefunds {
    base_url: url::Url,
    service_api_key: SecretString,
    http: reqwest::Client,
    budget: Option<RefundBudgetRepo>,
    retry_delays: Vec<Duration>,
    tasks: TaskTracker,
}

impl ChargeRefunds {
    /// Refunds against the Aether at `base_url`, with Beacon's service key
    pub(super) fn new(
        base_url: url::Url,
        service_api_key: SecretString,
        http: reqwest::Client,
    ) -> Self {
        Self {
            base_url,
            service_api_key,
            http,
            budget: None,
            retry_delays: RETRY_DELAYS.to_vec(),
            tasks: TaskTracker::new(),
        }
    }

    /// Count refunds against each workspace's daily budget in `budget`.
    /// Without one every refund is withheld: Beacon never refunds blind
    #[must_use]
    pub(super) fn with_budget(mut self, budget: RefundBudgetRepo) -> Self {
        self.budget = Some(budget);
        self
    }

    /// Wait this long between tries of a charge Aether cannot find yet
    #[must_use]
    pub(super) fn with_retry_delays(mut self, delays: Vec<Duration>) -> Self {
        self.retry_delays = delays;
        self
    }

    /// Refund the charges of `calls` to `entity` in the background, so the
    /// reply is never held up by it
    pub(super) fn spawn(
        &self,
        entity: BillingEntity,
        calls: Vec<ChargedCall>,
        reason: RefundReason,
    ) {
        if calls.iter().all(|call| call.charge_ids.is_empty()) {
            return;
        }
        let refunds = self.clone();
        self.tasks.spawn(async move {
            refunds.refund(&entity, &calls, reason).await;
        });
    }

    /// Wait for every refund started so far to finish (shutdown and tests)
    pub(super) async fn settled(&self) {
        self.tasks.close();
        self.tasks.wait().await;
        self.tasks.reopen();
    }

    /// Claim the refund against the workspace's daily budget, then reverse
    /// each charge
    async fn refund(&self, entity: &BillingEntity, calls: &[ChargedCall], reason: RefundReason) {
        let charged: Vec<&ChargedCall> = calls
            .iter()
            .filter(|call| !call.charge_ids.is_empty())
            .collect();
        let charge_ids: Vec<&str> = charged
            .iter()
            .flat_map(|call| call.charge_ids.iter().map(String::as_str))
            .collect();
        if charge_ids.is_empty() {
            return;
        }

        // A refund costs real model spend, so it must fit the workspace's
        // daily budget first. A budget that cannot answer withholds the
        // refund (the charges stand), never refunds blind
        let Some(budget) = &self.budget else {
            tracing::warn!(
                reason = reason.as_str(),
                charge_ids = ?charge_ids,
                why = "no refund budget",
                "refund withheld, charges stand"
            );
            return;
        };
        let cents = charged.iter().map(|call| call.real_cents).sum();
        match budget
            .claim(
                &entity.entity_id,
                cents,
                reason.failed_turn(),
                chrono::Utc::now(),
            )
            .await
        {
            Ok(true) => {}
            Ok(false) => {
                tracing::warn!(
                    workspace_id = %entity.entity_id,
                    reason = reason.as_str(),
                    charge_ids = ?charge_ids,
                    why = "daily refund budget spent",
                    "refund withheld, charges stand"
                );
                return;
            }
            Err(e) => {
                tracing::warn!(
                    workspace_id = %entity.entity_id,
                    reason = reason.as_str(),
                    charge_ids = ?charge_ids,
                    error = %e,
                    why = "refund budget unavailable",
                    "refund withheld, charges stand"
                );
                return;
            }
        }

        for charge_id in charge_ids {
            self.reverse_with_retries(entity, charge_id, reason).await;
        }
    }

    /// Reverse one charge, trying again while Aether cannot find it yet or
    /// cannot be reached. Safe to repeat: Aether reverses a charge at most once
    async fn reverse_with_retries(
        &self,
        entity: &BillingEntity,
        charge_id: &str,
        reason: RefundReason,
    ) {
        let mut outcome = self.reverse(entity, charge_id, reason).await;
        for delay in &self.retry_delays {
            if !matches!(outcome, Reversal::NotFound | Reversal::Unavailable(_)) {
                break;
            }
            tokio::time::sleep(*delay).await;
            outcome = self.reverse(entity, charge_id, reason).await;
        }

        match outcome {
            Reversal::Reversed => tracing::info!(
                workspace_id = %entity.entity_id,
                reason = reason.as_str(),
                charge_id,
                "refunded unused gateway charge"
            ),
            // An unmetered call (an allowance) leaves nothing to refund
            Reversal::NotFound => tracing::info!(
                workspace_id = %entity.entity_id,
                reason = reason.as_str(),
                charge_id,
                "no settled charge to refund"
            ),
            Reversal::Refused(error) | Reversal::Unavailable(error) => tracing::error!(
                workspace_id = %entity.entity_id,
                reason = reason.as_str(),
                charge_id,
                error = %error,
                "could not refund gateway charge, it stands"
            ),
        }
    }

    /// One reversal request
    async fn reverse(
        &self,
        entity: &BillingEntity,
        charge_id: &str,
        reason: RefundReason,
    ) -> Reversal {
        let url = match self.base_url.join(&format!(
            "credits/{BEACON_APP_ID}/{}/{}/reverse",
            entity.kind(),
            entity.entity_id
        )) {
            Ok(url) => url,
            Err(e) => return Reversal::Refused(format!("invalid reversal URL: {e}")),
        };

        let response = match self
            .http
            .post(url)
            .header("x-service-api-key", self.service_api_key.expose_secret())
            .json(&serde_json::json!({ "chargeId": charge_id, "reason": reason.as_str() }))
            .send()
            .await
        {
            Ok(response) => response,
            Err(e) => return Reversal::Unavailable(format!("reversal request failed: {e}")),
        };

        let status = response.status();
        if status.is_success() {
            Reversal::Reversed
        } else if status == reqwest::StatusCode::NOT_FOUND {
            Reversal::NotFound
        } else if status.is_server_error() || status == reqwest::StatusCode::TOO_MANY_REQUESTS {
            Reversal::Unavailable(format!("reversal returned {status}"))
        } else {
            Reversal::Refused(format!("reversal returned {status}"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whole_cents_rounds_up_and_ignores_nonsense() {
        assert_eq!(whole_cents(0.0), 0);
        assert_eq!(whole_cents(0.0001), 1);
        assert_eq!(whole_cents(0.42), 42);
        assert_eq!(whole_cents(1.005), 101);
        assert_eq!(whole_cents(-1.0), 0);
        assert_eq!(whole_cents(f64::NAN), 0);
    }

    #[test]
    fn only_a_failed_turn_counts_as_one() {
        assert!(RefundReason::AnswerFailed.failed_turn());
        assert!(!RefundReason::AnswerRetried.failed_turn());
        assert_eq!(RefundReason::AnswerFailed.as_str(), "answer_failed");
        assert_eq!(RefundReason::AnswerRetried.as_str(), "answer_retried");
    }
}
