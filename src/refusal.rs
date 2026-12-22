//! In-memory record of deletions Docker refused.
//!
//! Docker can decline a deletion for reasons its inventory does not expose.
//! Retrying on every pass costs a full revalidation per target and cannot
//! succeed until something changes, so an apply daemon holds a refused target
//! back until the resource looks different or [`REFUSAL_RETRY`] passes. A pass
//! in which the target is not eligible anyway does not end the hold. The record
//! only ever removes targets from a plan.

use crate::plan::{Action, Disposition, InventoryItem, Plan, ResourceKind};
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

    /// Forget refusals that expired, or whose resource changed or disappeared.
    ///
    /// `inventory` must be complete, because an absent resource counts as gone.
    pub fn forget_stale(&mut self, inventory: &[InventoryItem], now_epoch_seconds: i64) {
        let mut remembered = std::mem::take(&mut self.refusals);
        for item in inventory {
            let key = (item.kind, item.id.clone());
            if let Some(refusal) = remembered.remove(&key) {
                if refusal.covers(item, now_epoch_seconds) {
                    self.refusals.insert(key, refusal);
                }
            }
        }
    }

    /// Whether Docker recently refused to delete this exact resource.
    #[must_use]
    pub fn holds(&self, resource: &InventoryItem, now_epoch_seconds: i64) -> bool {
        self.refusals
            .get(&(resource.kind, resource.id.clone()))
            .is_some_and(|refusal| refusal.covers(resource, now_epoch_seconds))
    }

    /// Keep every planned removal that Docker already refused.
    ///
    /// Build-cache selection has already kept its refused records, so those
    /// only gain the reason.
    pub(crate) fn hold_back(&self, plan: &mut Plan, now_epoch_seconds: i64) {
        for decision in &mut plan.decisions {
            let kept_for_refusal = decision.resource.kind == ResourceKind::BuildCache
                && decision.disposition == Disposition::AuthorizedUnscoped;
            if (decision.action == Action::Remove || kept_for_refusal)
                && self.holds(&decision.resource, now_epoch_seconds)
            {
                decision.action = Action::Keep;
                decision.reason = format!(
                    "Docker refused this deletion; retried after {} or when the resource changes",
                    humantime::format_duration(REFUSAL_RETRY)
                );
            }
        }
    }
}

impl Refusal {
    fn covers(&self, resource: &InventoryItem, now_epoch_seconds: i64) -> bool {
        self.resource == *resource && !self.has_expired(now_epoch_seconds)
    }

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
    fn stale_refusals_are_forgotten_and_current_ones_kept() {
        let current = removal_plan(1).decisions.remove(0).resource;
        let changed = removal_plan(2).decisions.remove(0).resource;
        for (inventory, held) in [
            (vec![current.clone()], true),
            (vec![changed], false),
            (Vec::new(), false),
        ] {
            let mut memory = RefusalMemory::default();
            memory.record(&current, NOW);
            memory.forget_stale(&inventory, NOW + 60);
            assert_eq!(memory.holds(&current, NOW + 60), held, "{inventory:?}");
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
