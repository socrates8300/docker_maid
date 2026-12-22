//! In-memory record of deletions Docker refused.
//!
//! Docker can decline a deletion for reasons its inventory does not expose.
//! Retrying on every pass costs a full revalidation per target and cannot
//! succeed until something changes, so an apply daemon holds a refused target
//! back until the resource looks different or [`REFUSAL_RETRY`] passes. The
//! record only ever removes targets from a plan.

use crate::plan::{Action, InventoryItem, Plan, ResourceKind};
use std::collections::BTreeMap;
use std::time::Duration;

/// How long an unchanged resource is held back after Docker refuses it.
pub const REFUSAL_RETRY: Duration = Duration::from_hours(1);

#[derive(Debug)]
struct Refusal {
    resource: InventoryItem,
    refused_at: i64,
}

#[derive(Debug, Default)]
pub struct RefusalMemory {
    refusals: BTreeMap<(ResourceKind, String), Refusal>,
}

impl RefusalMemory {
    pub fn record(&mut self, resource: &InventoryItem, now_epoch_seconds: i64) {
        self.refusals.insert(
            (resource.kind, resource.id.clone()),
            Refusal {
                resource: resource.clone(),
                refused_at: now_epoch_seconds,
            },
        );
    }

    /// Keep every planned removal that Docker already refused.
    ///
    /// Refusals that expired, or whose resource changed or disappeared, are
    /// forgotten, so those targets stay in the plan.
    pub fn hold_back(&mut self, plan: &mut Plan, now_epoch_seconds: i64) {
        let mut remembered = std::mem::take(&mut self.refusals);
        for decision in &mut plan.decisions {
            if decision.action != Action::Remove {
                continue;
            }
            let key = (decision.resource.kind, decision.resource.id.clone());
            let Some(refusal) = remembered.remove(&key) else {
                continue;
            };
            if refusal.resource != decision.resource || refusal.has_expired(now_epoch_seconds) {
                continue;
            }
            decision.action = Action::Keep;
            decision.reason = format!(
                "Docker refused this deletion; retried after {} or when the resource changes",
                humantime::format_duration(REFUSAL_RETRY)
            );
            self.refusals.insert(key, refusal);
        }
    }
}

impl Refusal {
    /// A clock that moved backwards counts as expired rather than holding the
    /// target for an unknown time.
    fn has_expired(&self, now_epoch_seconds: i64) -> bool {
        now_epoch_seconds
            .checked_sub(self.refused_at)
            .and_then(|elapsed| u64::try_from(elapsed).ok())
            .is_none_or(|elapsed| elapsed >= REFUSAL_RETRY.as_secs())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::{Decision, Disposition, ResourceState};

    const NOW: i64 = 1_800_000_000;

    fn removal_plan(size: u64) -> Plan {
        Plan {
            decisions: vec![Decision {
                resource: InventoryItem {
                    kind: ResourceKind::BuildCache,
                    id: "stuck".to_owned(),
                    name: "stuck".to_owned(),
                    search_names: Vec::new(),
                    parent_ids: Vec::new(),
                    labels: BTreeMap::new(),
                    mounts: Vec::new(),
                    state: ResourceState::Available,
                    created_at: Some(1),
                    state_since: None,
                    size: Some(size),
                    referenced: false,
                    dangling: false,
                    system: false,
                },
                disposition: Disposition::AuthorizedUnscoped,
                matched_rule: Some("build-cache".to_owned()),
                action: Action::Remove,
                age_seconds: Some(9),
                reason: "fixture".to_owned(),
            }],
        }
    }

    fn pending_after_refusal(plan: &mut Plan, now: i64) -> usize {
        let mut memory = RefusalMemory::default();
        memory.record(&removal_plan(1).decisions[0].resource, NOW);
        memory.hold_back(plan, now);
        plan.pending_count()
    }

    #[test]
    fn an_unchanged_refused_target_is_kept_with_the_reason() {
        let mut plan = removal_plan(1);
        assert_eq!(pending_after_refusal(&mut plan, NOW + 60), 0);
        assert!(plan.decisions[0].reason.contains("Docker refused"));
    }

    #[test]
    fn a_hold_survives_repeated_passes() {
        let mut memory = RefusalMemory::default();
        memory.record(&removal_plan(1).decisions[0].resource, NOW);
        for pass in 1..4 {
            let mut plan = removal_plan(1);
            memory.hold_back(&mut plan, NOW + pass);
            assert_eq!(plan.pending_count(), 0, "pass {pass}");
        }
    }

    #[test]
    fn a_changed_resource_is_retried() {
        assert_eq!(pending_after_refusal(&mut removal_plan(2), NOW + 60), 1);
    }

    #[test]
    fn an_expired_refusal_is_retried() {
        let retry = i64::try_from(REFUSAL_RETRY.as_secs()).expect("retry fits i64");
        assert_eq!(
            pending_after_refusal(&mut removal_plan(1), NOW + retry - 1),
            0
        );
        assert_eq!(pending_after_refusal(&mut removal_plan(1), NOW + retry), 1);
    }

    #[test]
    fn a_clock_that_moved_backwards_does_not_extend_the_hold() {
        assert_eq!(pending_after_refusal(&mut removal_plan(1), NOW - 60), 1);
    }
}
