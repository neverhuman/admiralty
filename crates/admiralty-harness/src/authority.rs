//! Trusted-local Store authorities backed by durable `harness_verdicts`.
//!
//! `DecisionLedger` is rebuilt from SQLite `harness_verdicts` on startup and
//! rechecked by the sole writer before authorizing any `DecideCandidate` transition.
//! Worker claims or unrecorded verdicts are always denied.

use admiralty_core::{
    AttemptId, LifecycleAction, LifecycleCommand, SourceIdentity, TaskId, TaskView,
    harness::HarnessAttemptVerdict,
};
use admiralty_store::{
    LifecycleAuthority, LifecycleEffect, Store, StoreAuthorities,
    harness::{HarnessQuery, HarnessQueryResult},
};
use std::{
    collections::HashMap,
    sync::{Arc, RwLock},
};

pub const HARNESS_VERIFIER_PRODUCER: &str = "harness.verifier";
pub const HARNESS_CAPTAIN_PRODUCER: &str = "harness.captain";

/// In-memory ledger of verified candidate verdicts synchronized with SQLite `harness_verdicts`.
#[derive(Default)]
pub struct DecisionLedger {
    verdicts: RwLock<HashMap<(TaskId, AttemptId), HarnessAttemptVerdict>>,
}

impl DecisionLedger {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn from_store(store: &Store) -> admiralty_store::Result<Self> {
        let ledger = Self::new();
        if let HarnessQueryResult::Verdicts(verdicts) =
            store.harness_query(HarnessQuery::ListVerdicts { order_id: None })?
        {
            for verdict in verdicts {
                ledger.record(verdict);
            }
        }
        Ok(ledger)
    }

    pub fn record(&self, verdict: HarnessAttemptVerdict) {
        if let Ok(mut guard) = self.verdicts.write() {
            guard.insert(
                (verdict.task_id.clone(), verdict.attempt_id.clone()),
                verdict,
            );
        }
    }

    pub fn get(&self, task_id: &TaskId, attempt_id: &AttemptId) -> Option<HarnessAttemptVerdict> {
        self.verdicts
            .read()
            .ok()
            .and_then(|guard| guard.get(&(task_id.clone(), attempt_id.clone())).cloned())
    }
}

/// Fail-closed `LifecycleAuthority` for the `trusted_local` execution profile.
///
/// - `DecideCandidate`: requires `source.producer_id == "harness.verifier"` AND an
///   exact matching verdict in [`DecisionLedger`] whose `accepted` boolean matches the
///   requested decision.
/// - `CloseAttempt`, `Retry`, `CancelPending`: requires `source.producer_id == "harness.captain"`.
/// - `ReviseContract`: denied through this authority (immutable contracts; amendments create new tasks).
pub struct TrustedLocalLifecycleAuthority {
    ledger: Arc<DecisionLedger>,
}

impl TrustedLocalLifecycleAuthority {
    pub fn new(ledger: Arc<DecisionLedger>) -> Self {
        Self { ledger }
    }
}

impl LifecycleAuthority for TrustedLocalLifecycleAuthority {
    fn authorize(
        &self,
        source: &SourceIdentity,
        command: &LifecycleCommand,
        _task: &TaskView,
        _effect: Option<&LifecycleEffect<'_>>,
    ) -> bool {
        match &command.action {
            LifecycleAction::DecideCandidate {
                attempt_id,
                accepted,
                evidence,
                ..
            } => {
                if source.producer_id != HARNESS_VERIFIER_PRODUCER
                    || evidence.verifier.as_str() != HARNESS_VERIFIER_PRODUCER
                {
                    return false;
                }
                self.ledger
                    .get(&command.task_id, attempt_id)
                    .is_some_and(|verdict| {
                        verdict.accepted == *accepted
                            && verdict.candidate_commit == evidence.source_commit_sha
                    })
            }
            LifecycleAction::CloseAttempt { .. }
            | LifecycleAction::Retry { .. }
            | LifecycleAction::CancelPending { .. } => {
                source.producer_id == HARNESS_CAPTAIN_PRODUCER
            }
            LifecycleAction::ReviseContract { .. } => false,
        }
    }
}

/// Builds a `StoreAuthorities` bundle installing the `trusted_local` lifecycle authority.
pub fn install_trusted_local_authorities(ledger: Arc<DecisionLedger>) -> StoreAuthorities {
    StoreAuthorities {
        lifecycle: Some(Arc::new(TrustedLocalLifecycleAuthority::new(ledger))),
        ..StoreAuthorities::default()
    }
}
