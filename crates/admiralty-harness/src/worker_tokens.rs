//! Short-lived per-run task-scoped bearer tokens for MCP worker tools.
//!
//! Each worker attempt receives a fresh random bearer token bound strictly to its
//! `(run_id, order_id, project_id, task_id, attempt_id, dependencies)`. The token
//! is kept in memory only, validated in constant time, expires automatically, and
//! is revoked immediately when the worker run finishes (or its [`ScopedTokenGuard`]
//! is dropped).

use admiralty_core::{AttemptId, ProjectId, TaskId};
use chrono::{DateTime, Utc};
use std::{
    collections::HashMap,
    sync::{Arc, RwLock},
    time::Duration,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkerTokenScope {
    pub run_id: String,
    pub order_id: String,
    pub project_id: ProjectId,
    pub task_id: TaskId,
    pub attempt_id: AttemptId,
    pub dependencies: Vec<TaskId>,
    pub issued_utc: String,
    pub expires_at: DateTime<Utc>,
}

#[derive(Clone, Debug)]
pub struct IssuedWorkerToken {
    pub token: String,
    pub scope: WorkerTokenScope,
}

#[derive(Default)]
pub struct WorkerTokenRegistry {
    /// Map from `run_id` -> `(raw_token, scope)`.
    tokens: RwLock<HashMap<String, (String, WorkerTokenScope)>>,
}

impl WorkerTokenRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Issues a new 64-hex-char bearer token bound to `scope`, replacing any previous
    /// token for the same `run_id`.
    #[allow(clippy::too_many_arguments)]
    pub fn issue(
        &self,
        run_id: String,
        order_id: String,
        project_id: ProjectId,
        task_id: TaskId,
        attempt_id: AttemptId,
        dependencies: Vec<TaskId>,
        ttl: Duration,
        now: DateTime<Utc>,
    ) -> IssuedWorkerToken {
        let token = format!(
            "{}{}",
            uuid::Uuid::new_v4().simple(),
            uuid::Uuid::new_v4().simple()
        );
        let ttl_chrono =
            chrono::Duration::from_std(ttl).unwrap_or_else(|_| chrono::Duration::seconds(3600));
        let scope = WorkerTokenScope {
            run_id: run_id.clone(),
            order_id,
            project_id,
            task_id,
            attempt_id,
            dependencies,
            issued_utc: now.to_rfc3339(),
            expires_at: now + ttl_chrono,
        };
        if let Ok(mut guard) = self.tokens.write() {
            guard.insert(run_id, (token.clone(), scope.clone()));
        }
        IssuedWorkerToken { token, scope }
    }

    /// Issues a token wrapped in an RAII [`ScopedTokenGuard`] that revokes automatically on drop.
    #[allow(clippy::too_many_arguments)]
    pub fn issue_guarded(
        self: &Arc<Self>,
        run_id: String,
        order_id: String,
        project_id: ProjectId,
        task_id: TaskId,
        attempt_id: AttemptId,
        dependencies: Vec<TaskId>,
        ttl: Duration,
        now: DateTime<Utc>,
    ) -> ScopedTokenGuard {
        let issued = self.issue(
            run_id,
            order_id,
            project_id,
            task_id,
            attempt_id,
            dependencies,
            ttl,
            now,
        );
        ScopedTokenGuard {
            registry: Arc::clone(self),
            issued,
        }
    }

    /// Authenticates a bearer token in constant time across active non-expired entries.
    pub fn authenticate(&self, raw_token: &str, now: DateTime<Utc>) -> Option<WorkerTokenScope> {
        if raw_token.len() < 32 {
            return None;
        }
        let guard = self.tokens.read().ok()?;
        let mut matched: Option<WorkerTokenScope> = None;
        for (stored, scope) in guard.values() {
            if constant_time_eq(stored.as_bytes(), raw_token.as_bytes()) && now <= scope.expires_at
            {
                matched = Some(scope.clone());
            }
        }
        matched
    }

    pub fn revoke_run(&self, run_id: &str) -> bool {
        self.tokens
            .write()
            .ok()
            .and_then(|mut guard| guard.remove(run_id))
            .is_some()
    }

    pub fn active_count(&self) -> usize {
        self.tokens.read().map(|g| g.len()).unwrap_or(0)
    }
}

pub struct ScopedTokenGuard {
    registry: Arc<WorkerTokenRegistry>,
    issued: IssuedWorkerToken,
}

impl ScopedTokenGuard {
    pub fn token(&self) -> &str {
        &self.issued.token
    }

    pub fn scope(&self) -> &WorkerTokenScope {
        &self.issued.scope
    }
}

impl Drop for ScopedTokenGuard {
    fn drop(&mut self) {
        self.registry.revoke_run(&self.issued.scope.run_id);
    }
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&a, &b) in left.iter().zip(right.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scoped_token_authenticates_and_revokes_on_drop() {
        let reg = Arc::new(WorkerTokenRegistry::new());
        let now = Utc::now();
        let token_copy;
        {
            let guard = reg.issue_guarded(
                "run-1".into(),
                "ord-1".into(),
                ProjectId::new("proj-a").expect("proj"),
                TaskId::new("task-1").expect("task"),
                AttemptId::new("att-1").expect("att"),
                vec![TaskId::new("dep-0").expect("dep")],
                Duration::from_secs(1800),
                now,
            );
            token_copy = guard.token().to_owned();
            assert_eq!(token_copy.len(), 64);
            let scope = reg.authenticate(&token_copy, now).expect("valid token");
            assert_eq!(scope.task_id.as_str(), "task-1");
            assert!(
                reg.authenticate(&token_copy, now + chrono::Duration::hours(1))
                    .is_none()
            );
            assert!(
                reg.authenticate("wrong-token-of-sufficient-length-0123456789", now)
                    .is_none()
            );
        }
        assert!(reg.authenticate(&token_copy, now).is_none());
        assert_eq!(reg.active_count(), 0);
    }
}
