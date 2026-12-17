use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::packs::ModState;

#[allow(dead_code)]
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SyncKind {
    /// Updated in the source, untouched in the fork
    TakeSource,
    /// New in the source, not in the fork
    Add,
    /// Removed from the source, still in the fork
    OfferRemove,
    /// Updated in the source, removed from the fork
    StaysRemoved,
    /// The source and the fork both changed it, to different files
    Conflict,
}

impl SyncKind {
    /// Rows a sync applies without asking
    #[allow(dead_code)]
    pub fn is_automatic(self) -> bool {
        matches!(self, SyncKind::TakeSource | SyncKind::Add)
    }
}

#[allow(dead_code)]
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SyncChoice {
    /// Take the source's state, which for OfferRemove means removing the mod
    Take,
    /// Keep the fork's state
    Keep,
}

#[allow(dead_code)]
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct SyncItem {
    pub mod_id: String,
    pub name: String,
    pub kind: SyncKind,
    pub default_choice: SyncChoice,
    pub source: Option<ModState>,
    pub fork: Option<ModState>,
}

/// Compares a fork with its source against the base they share, one row per mod that needs showing, sorted by mod id.
/// A mod the source did not change, or that the fork already matches, gives no row.
#[allow(dead_code)]
pub fn plan_sync(base: &BTreeMap<String, ModState>, source: &BTreeMap<String, ModState>, fork: &BTreeMap<String, ModState>) -> Vec<SyncItem> {
    let mut ids: Vec<&String> = base.keys().chain(source.keys()).collect();
    ids.sort();
    ids.dedup();
    let mut items = Vec::new();
    for id in ids {
        let (b, s, f) = (base.get(id), source.get(id), fork.get(id));
        let kind = match (b, s, f) {
            (Some(b), Some(s), _) if b.hash == s.hash => continue,
            (_, Some(s), Some(f)) if f.hash == s.hash => continue,
            (Some(_), Some(_), None) => SyncKind::StaysRemoved,
            (Some(b), Some(_), Some(f)) if f.hash == b.hash => SyncKind::TakeSource,
            (None, Some(_), None) => SyncKind::Add,
            (_, Some(_), Some(_)) => SyncKind::Conflict,
            // A mod the fork changed and the source removed is also only offered
            (Some(_), None, Some(_)) => SyncKind::OfferRemove,
            (_, None, _) => continue,
        };
        let default_choice = if kind.is_automatic() { SyncChoice::Take } else { SyncChoice::Keep };
        let name = s.or(f).or(b).map(|m| m.name.clone()).unwrap_or_default();
        items.push(SyncItem { mod_id: id.clone(), name, kind, default_choice, source: s.cloned(), fork: f.cloned() });
    }
    items
}

/// The base to save after a sync. It becomes the source's state, except that every row of `plan` whose mod id
/// is not in `settled` keeps its old base entry, or stays absent, so it shows again next time.
/// `settled` holds the rows that were applied or decided either way. A StaysRemoved row needs no decision and always settles.
#[allow(dead_code)]
pub fn next_base(
    base: &BTreeMap<String, ModState>,
    source: &BTreeMap<String, ModState>,
    plan: &[SyncItem],
    settled: &[String],
) -> BTreeMap<String, ModState> {
    let mut next = source.clone();
    for item in plan {
        if item.kind == SyncKind::StaysRemoved || settled.contains(&item.mod_id) {
            continue;
        }
        match base.get(&item.mod_id) {
            Some(old) => next.insert(item.mod_id.clone(), old.clone()),
            None => next.remove(&item.mod_id),
        };
    }
    next
}

#[cfg(test)]
mod tests {
    use super::*;

    fn st(name: &str, hash: &str) -> ModState {
        ModState { name: name.into(), hash: hash.into(), ..Default::default() }
    }

    fn map(items: &[(&str, &str)]) -> BTreeMap<String, ModState> {
        items.iter().map(|(id, hash)| (id.to_string(), st(&format!("Mod {}", id), hash))).collect()
    }

    fn one(base: &[(&str, &str)], source: &[(&str, &str)], fork: &[(&str, &str)]) -> Vec<(SyncKind, SyncChoice)> {
        plan_sync(&map(base), &map(source), &map(fork)).into_iter().map(|i| (i.kind, i.default_choice)).collect()
    }

    #[test]
    fn updated_in_source_unchanged_in_fork_takes_the_source() {
        let plan = plan_sync(&map(&[("1", "a")]), &map(&[("1", "b")]), &map(&[("1", "a")]));
        assert_eq!(plan, [SyncItem {
            mod_id: "1".into(), name: "Mod 1".into(), kind: SyncKind::TakeSource, default_choice: SyncChoice::Take,
            source: Some(st("Mod 1", "b")), fork: Some(st("Mod 1", "a")),
        }]);
    }

    #[test]
    fn added_in_source_not_in_fork_is_added() {
        assert_eq!(one(&[], &[("1", "a")], &[]), [(SyncKind::Add, SyncChoice::Take)]);
    }

    #[test]
    fn removed_from_source_unchanged_in_fork_is_offered() {
        assert_eq!(one(&[("1", "a")], &[], &[("1", "a")]), [(SyncKind::OfferRemove, SyncChoice::Keep)]);
    }

    #[test]
    fn removed_from_source_changed_in_fork_is_offered() {
        assert_eq!(one(&[("1", "a")], &[], &[("1", "c")]), [(SyncKind::OfferRemove, SyncChoice::Keep)]);
    }

    #[test]
    fn removed_from_both_gives_nothing() {
        assert!(one(&[("1", "a")], &[], &[]).is_empty());
    }

    #[test]
    fn updated_in_source_removed_from_fork_stays_removed() {
        assert_eq!(one(&[("1", "a")], &[("1", "b")], &[]), [(SyncKind::StaysRemoved, SyncChoice::Keep)]);
    }

    #[test]
    fn updated_in_both_is_a_conflict() {
        assert_eq!(one(&[("1", "a")], &[("1", "b")], &[("1", "c")]), [(SyncKind::Conflict, SyncChoice::Keep)]);
    }

    #[test]
    fn updated_in_both_to_the_same_files_gives_nothing() {
        assert!(one(&[("1", "a")], &[("1", "b")], &[("1", "b")]).is_empty());
    }

    #[test]
    fn unchanged_in_source_gives_nothing_whatever_the_fork_did() {
        for fork in [&[("1", "a")][..], &[("1", "c")], &[]] {
            assert!(one(&[("1", "a")], &[("1", "a")], fork).is_empty());
        }
    }

    #[test]
    fn added_in_both_with_the_same_hash_gives_nothing() {
        assert!(one(&[], &[("1", "a")], &[("1", "a")]).is_empty());
    }

    #[test]
    fn added_in_both_with_another_hash_is_a_conflict() {
        assert_eq!(one(&[], &[("1", "a")], &[("1", "c")]), [(SyncKind::Conflict, SyncChoice::Keep)]);
    }

    #[test]
    fn added_only_in_fork_is_left_alone() {
        assert!(one(&[], &[], &[("1", "a")]).is_empty());
    }

    #[test]
    fn rows_are_sorted_by_mod_id_and_named_from_the_source() {
        let mut source = map(&[("1", "b"), ("3", "a")]);
        source.get_mut("1").unwrap().name = "Renamed".into();
        let plan = plan_sync(&map(&[("1", "a"), ("2", "a")]), &source, &map(&[("1", "a"), ("2", "a")]));
        let rows: Vec<_> = plan.iter().map(|i| (i.mod_id.as_str(), i.name.as_str(), i.kind)).collect();
        assert_eq!(rows, [("1", "Renamed", SyncKind::TakeSource), ("2", "Mod 2", SyncKind::OfferRemove), ("3", "Mod 3", SyncKind::Add)]);
    }

    fn sample() -> (BTreeMap<String, ModState>, BTreeMap<String, ModState>, Vec<SyncItem>) {
        let base = map(&[("1", "a"), ("2", "a"), ("4", "a"), ("5", "a"), ("6", "a")]);
        let source = map(&[("1", "b"), ("3", "a"), ("4", "b"), ("5", "b"), ("6", "a"), ("7", "a")]);
        let fork = map(&[("1", "a"), ("2", "a"), ("5", "c"), ("6", "c"), ("7", "a"), ("8", "a")]);
        let plan = plan_sync(&base, &source, &fork);
        let kinds: Vec<_> = plan.iter().map(|i| (i.mod_id.as_str(), i.kind)).collect();
        assert_eq!(kinds, [("1", SyncKind::TakeSource), ("2", SyncKind::OfferRemove), ("3", SyncKind::Add), ("4", SyncKind::StaysRemoved), ("5", SyncKind::Conflict)]);
        (base, source, plan)
    }

    #[test]
    fn next_base_is_the_source_when_every_row_is_settled() {
        let (base, source, plan) = sample();
        let settled: Vec<String> = ["1", "2", "3", "5"].map(String::from).to_vec();
        assert_eq!(next_base(&base, &source, &plan, &settled), source);
    }

    #[test]
    fn next_base_keeps_unsettled_rows_as_they_were() {
        let (base, source, plan) = sample();
        let next = next_base(&base, &source, &plan, &[]);
        let hashes: Vec<_> = next.iter().map(|(id, m)| (id.as_str(), m.hash.as_str())).collect();
        assert_eq!(hashes, [("1", "a"), ("2", "a"), ("4", "b"), ("5", "a"), ("6", "a"), ("7", "a")]);
        assert!(plan_sync(&next, &source, &map(&[("1", "a"), ("2", "a")])).iter().any(|i| i.mod_id == "3" && i.kind == SyncKind::Add));
    }

    #[test]
    fn next_base_after_only_automatic_rows_shows_the_rest_again() {
        let (base, source, plan) = sample();
        let auto: Vec<String> = plan.iter().filter(|i| i.kind.is_automatic()).map(|i| i.mod_id.clone()).collect();
        let next = next_base(&base, &source, &plan, &auto);
        let fork = map(&[("1", "b"), ("2", "a"), ("3", "a"), ("5", "c"), ("6", "c"), ("7", "a"), ("8", "a")]);
        let again: Vec<_> = plan_sync(&next, &source, &fork).into_iter().map(|i| (i.mod_id, i.kind)).collect();
        assert_eq!(again, [("2".to_string(), SyncKind::OfferRemove), ("5".to_string(), SyncKind::Conflict)]);
    }
}
