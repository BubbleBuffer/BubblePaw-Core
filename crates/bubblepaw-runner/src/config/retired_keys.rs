//! Config keys that earlier releases accepted and later ones removed. A retired
//! key is dropped with one warning instead of failing startup; every other
//! unknown key is still rejected by `validate_keys`.
use super::*;

/// Dotted paths; a retired table takes its whole subtree with it.
pub(super) const RETIRED_KEYS: &[&str] = &[
    "roles.chapter",
    "roles.decider",
    "context.strategy",
    "context.classical",
    "context.lcm.compactor",
    "context.lcm.decider_enabled",
    "context.lcm.source_target_tokens",
    "context.lcm.source_max_tokens",
    "context.lcm.chapter_budget_percent",
    "context.lcm.chapter_summary_max_tokens",
    "context.lcm.chapter_description_tokens",
    "context.lcm.chapter_rollover_tokens",
    "context.lcm.decision_context_tokens",
    "context.lcm.index_tokens",
    "context.lcm.apply_target_tokens",
    "web",
];

/// Remove retired keys from `entry` and return the dotted names that were
/// dropped. Keys are matched structurally, so a quoted key that literally
/// contains dots is not a retired path. An entry that is itself a retired key
/// becomes an empty root override, which `apply` ignores.
pub(super) fn strip_retired(entry: &mut Override) -> Vec<String> {
    let path: Vec<String> = entry
        .path
        .split('.')
        .filter(|p| !p.is_empty())
        .map(str::to_owned)
        .collect();
    let mut dropped = Vec::new();
    for retired in RETIRED_KEYS {
        let parts: Vec<&str> = retired.split('.').collect();
        if path.len() >= parts.len() && path.iter().zip(&parts).all(|(a, b)| a == b) {
            entry.path = String::new();
            entry.value = Value::Table(Default::default());
            return vec![(*retired).to_owned()];
        }
        if path.len() < parts.len()
            && path.iter().zip(&parts).all(|(a, b)| a == b)
            && remove_nested(&mut entry.value, &parts[path.len()..])
        {
            dropped.push((*retired).to_owned());
        }
    }
    if !dropped.is_empty() && entry.value.as_table().is_some_and(|t| t.is_empty()) {
        // An empty table would replace the whole section when merged.
        entry.path = String::new();
    }
    dropped
}

/// Removes the key at `parts` below `value`, pruning tables the removal emptied.
fn remove_nested(value: &mut Value, parts: &[&str]) -> bool {
    let Some((first, rest)) = parts.split_first() else {
        return false;
    };
    let Some(table) = value.as_table_mut() else {
        return false;
    };
    if rest.is_empty() {
        return table.remove(*first).is_some();
    }
    let removed = table
        .get_mut(*first)
        .is_some_and(|child| remove_nested(child, rest));
    if removed
        && table
            .get(*first)
            .and_then(Value::as_table)
            .is_some_and(|t| t.is_empty())
    {
        table.remove(*first);
    }
    removed
}
