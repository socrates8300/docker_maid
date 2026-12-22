//! Which build-cache records a policy may remove, leaves first.
//!
//! Docker reports the parent of a live cache record as neither in use nor
//! shared, but its prune endpoint silently declines to delete the parent while
//! the child exists. A record is therefore a candidate only once every record
//! that descends from it is already selected.

use crate::plan::{age_seconds, format_duration, InventoryItem};
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

/// Build-cache records one plan may remove, and why the others stay.
#[derive(Debug, Default)]
pub(crate) struct CacheSelection {
    /// Reason for each selected record, by ID.
    pub removals: BTreeMap<String, String>,
    /// Records the policy wants gone but a kept descendant holds back.
    pub held_by_child: BTreeSet<String>,
}

/// Select records older than `older_than`, then the oldest remaining ones until
/// the cache fits `max_bytes` or no candidate is left.
///
/// `retained` names records that must stay whatever their age: in use,
/// protected, or already refused by Docker. Only bytes of records actually
/// selected count toward the budget.
pub(crate) fn select(
    cache: &[&InventoryItem],
    now: i64,
    older_than: Option<Duration>,
    max_bytes: Option<u64>,
    retained: impl Fn(&InventoryItem) -> bool,
) -> CacheSelection {
    let total_bytes = cache
        .iter()
        .filter_map(|item| item.size)
        .fold(0_u64, u64::saturating_add);
    let aged_seconds = |item: &InventoryItem| {
        let age = age_seconds(now, last_used(item))?;
        older_than
            .is_some_and(|threshold| age >= threshold.as_secs())
            .then_some(age)
    };
    let mut remaining_bytes = total_bytes;
    let mut removals = BTreeMap::new();
    let mut walk = LeafFirst::new(cache, |item| last_used(item).is_some() && !retained(item));

    while let Some(item) = walk.next_oldest() {
        let reason = if let Some(age) = aged_seconds(item) {
            format!(
                "authorized-unscoped build cache; last-use age {} meets {}",
                format_duration(age),
                format_duration(older_than.unwrap_or_default().as_secs())
            )
        } else if let Some(budget) = max_bytes.filter(|budget| remaining_bytes > *budget) {
            if item.size.is_none() {
                continue;
            }
            format!(
                "authorized-unscoped build cache; oldest-first removal reduces cache from {total_bytes} bytes toward {budget} bytes"
            )
        } else {
            // Candidates come oldest first, so no later one is old enough.
            break;
        };
        remaining_bytes = remaining_bytes.saturating_sub(item.size.unwrap_or(0));
        removals.insert(item.id.clone(), reason);
        walk.release_parents(item);
    }

    let over_budget = max_bytes.is_some_and(|budget| remaining_bytes > budget);
    let held_by_child = walk
        .waiting()
        .filter(|item| aged_seconds(item).is_some() || over_budget && item.size.is_some())
        .map(|item| item.id.clone())
        .collect();
    CacheSelection {
        removals,
        held_by_child,
    }
}

/// Order records exactly as [`select`] picks them: oldest first, but never a
/// parent before its children.
///
/// Deleting in this order keeps a budget selection stable, because rebuilding
/// it after each deletion then yields the rest of the same list. Records in a
/// parent cycle come last.
pub(crate) fn removal_order<'a>(records: &[&'a InventoryItem]) -> Vec<&'a InventoryItem> {
    let mut walk = LeafFirst::new(records, |_| true);
    let mut ordered = Vec::with_capacity(records.len());
    while let Some(item) = walk.next_oldest() {
        ordered.push(item);
        walk.release_parents(item);
    }
    ordered.extend(walk.waiting());
    ordered
}

fn last_used(item: &InventoryItem) -> Option<i64> {
    item.state_since.or(item.created_at)
}

/// Offers eligible records oldest first, each only after all of its children
/// have been released.
struct LeafFirst<'a> {
    eligible: BTreeMap<&'a str, &'a InventoryItem>,
    children_left: BTreeMap<&'a str, usize>,
    ready: BTreeSet<(Option<i64>, &'a str)>,
}

impl<'a> LeafFirst<'a> {
    fn new(cache: &[&'a InventoryItem], is_eligible: impl Fn(&InventoryItem) -> bool) -> Self {
        let mut children_left = BTreeMap::new();
        for parent in cache.iter().flat_map(|item| &item.parent_ids) {
            *children_left.entry(parent.as_str()).or_insert(0) += 1;
        }
        let eligible = cache
            .iter()
            .filter(|item| is_eligible(item))
            .map(|item| (item.id.as_str(), *item))
            .collect::<BTreeMap<_, _>>();
        let ready = eligible
            .iter()
            .filter(|(id, _)| !children_left.contains_key(*id))
            .map(|(id, item)| (last_used(item), *id))
            .collect();
        Self {
            eligible,
            children_left,
            ready,
        }
    }

    fn next_oldest(&mut self) -> Option<&'a InventoryItem> {
        let (_, id) = self.ready.pop_first()?;
        self.eligible.get(id).copied()
    }

    fn release_parents(&mut self, item: &'a InventoryItem) {
        for parent in &item.parent_ids {
            let Some(left) = self.children_left.get_mut(parent.as_str()) else {
                continue;
            };
            *left -= 1;
            if *left == 0 {
                self.children_left.remove(parent.as_str());
                if let Some(ready) = self.eligible.get(parent.as_str()) {
                    self.ready.insert((last_used(ready), ready.id.as_str()));
                }
            }
        }
    }

    /// Eligible records that still have an unreleased child.
    fn waiting(&self) -> impl Iterator<Item = &'a InventoryItem> + '_ {
        self.eligible
            .iter()
            .filter(|(id, _)| self.children_left.contains_key(*id))
            .map(|(_, item)| *item)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::{ResourceKind, ResourceState};

    const NOW: i64 = 2_000_000;

    fn record(id: &str, parents: &[&str], age: i64, size: Option<u64>) -> InventoryItem {
        InventoryItem {
            kind: ResourceKind::BuildCache,
            id: id.to_owned(),
            name: id.to_owned(),
            search_names: Vec::new(),
            parent_ids: parents.iter().map(|id| (*id).to_owned()).collect(),
            labels: BTreeMap::new(),
            mounts: Vec::new(),
            state: ResourceState::Available,
            created_at: None,
            state_since: Some(NOW - age),
            size,
            referenced: false,
            dangling: false,
            system: false,
        }
    }

    fn removed(cache: &[InventoryItem], max_bytes: u64, retained: &[&str]) -> Vec<String> {
        let cache = cache.iter().collect::<Vec<_>>();
        select(&cache, NOW, None, Some(max_bytes), |item| {
            retained.contains(&item.id.as_str())
        })
        .removals
        .into_keys()
        .collect()
    }

    #[test]
    fn a_budget_is_met_from_leaves_when_the_oldest_records_are_held_parents() {
        let cache = [
            record("base", &[], 900, Some(100)),
            record("live", &["base"], 1, Some(10)),
            record("old-leaf", &[], 500, Some(30)),
            record("new-leaf", &[], 100, Some(30)),
        ];
        assert_eq!(removed(&cache, 140, &["live"]), ["old-leaf"]);
        assert_eq!(removed(&cache, 0, &["live"]), ["new-leaf", "old-leaf"]);
    }

    #[test]
    fn a_parent_becomes_a_candidate_once_all_its_children_are_selected() {
        let cache = [
            record("base", &[], 900, Some(10)),
            record("left", &["base"], 800, Some(10)),
            record("right", &["base"], 700, Some(10)),
            record("newest", &[], 1, Some(10)),
        ];
        assert_eq!(removed(&cache, 30, &[]), ["left"]);
        assert_eq!(removed(&cache, 10, &[]), ["base", "left", "right"]);
    }

    #[test]
    fn an_unsized_record_does_not_stop_the_budget_search() {
        let cache = [
            record("unsized", &[], 900, None),
            record("sized", &[], 100, Some(10)),
        ];
        assert_eq!(removed(&cache, 0, &[]), ["sized"]);
    }

    #[test]
    fn records_in_a_parent_cycle_are_kept() {
        let cache = [
            record("a", &["b"], 900, Some(10)),
            record("b", &["a"], 900, Some(10)),
        ];
        assert!(removed(&cache, 0, &[]).is_empty());
    }

    #[test]
    fn deleting_in_removal_order_leaves_the_rest_of_the_selection_unchanged() {
        let mut cache = vec![
            record("p", &[], 1_000, Some(10)),
            record("a", &[], 500, Some(10)),
            record("b", &["p"], 400, Some(10)),
            record("newest", &[], 1, Some(10)),
        ];
        let mut expected = removed(&cache, 20, &[]);
        assert_eq!(expected, ["a", "b"]);
        let selected = cache
            .iter()
            .filter(|item| expected.contains(&item.id))
            .collect::<Vec<_>>();
        let order = removal_order(&selected)
            .into_iter()
            .map(|item| item.id.clone())
            .collect::<Vec<_>>();
        for id in order {
            cache.retain(|item| item.id != id);
            expected.retain(|kept| *kept != id);
            assert_eq!(removed(&cache, 20, &[]), expected, "after deleting {id}");
        }
    }
}
