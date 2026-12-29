//! What the generated code holds, and how it differs from the code generated last time.

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;

use crate::api::{CodeFile, CodeSummary, CodeType};
use crate::output::{count, plain};

const HEADER: &str = "// Summary: ";

const HEADER_END: &str = "// </auto-generated>";

const NAMED: usize = 10;

const KINDS: &[(&str, &[&str])] = &[
    ("document", &["document"]),
    ("singleton", &["singleton"]),
    ("component", &["component"]),
    ("player data type", &["player_singleton", "player_record"]),
    ("value set", &["value_set"]),
];

#[derive(Debug, Default, PartialEq, Serialize)]
pub struct Differences {
    pub added: Vec<String>,
    pub removed: Vec<String>,
    pub changed: Vec<String>,
}

impl Differences {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// How `new` differs from the summary in the header of the first of `files` whose `existing`
/// bytes have one, or `None` when none has.
pub fn since_last(
    files: &[CodeFile],
    existing: &[Option<Vec<u8>>],
    new: &CodeSummary,
) -> Option<Differences> {
    files.iter().zip(existing).find_map(|(file, old)| {
        let old = old.as_deref()?;
        if old == file.content.as_bytes() {
            return header(&file.content).map(|_| Differences::default());
        }
        let old = serde_json::from_str(header(std::str::from_utf8(old).ok()?)?).ok()?;
        Some(differences(&old, new))
    })
}

fn header(content: &str) -> Option<&str> {
    content
        .lines()
        .take_while(|line| *line != HEADER_END)
        .find_map(|line| line.strip_prefix(HEADER))
}

pub fn differences(old: &CodeSummary, new: &CodeSummary) -> Differences {
    let (old, new) = (by_name(old), by_name(new));
    let shared: Vec<(&str, &CodeType, &CodeType)> = new
        .iter()
        .filter_map(|(name, new)| Some((*name, *old.get(name)?, *new)))
        .collect();
    let sorted = |names: Vec<String>, counters: Vec<String>| -> Vec<String> {
        names
            .into_iter()
            .chain(counters)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    };
    Differences {
        added: sorted(
            missing_from(&new, &old),
            shared
                .iter()
                .flat_map(|(name, old, new)| counters_only_in(name, new, old))
                .collect(),
        ),
        removed: sorted(
            missing_from(&old, &new),
            shared
                .iter()
                .flat_map(|(name, old, new)| counters_only_in(name, old, new))
                .collect(),
        ),
        changed: shared
            .iter()
            .filter_map(|(name, old, new)| change(name, old, new))
            .collect(),
    }
}

/// The counters of `these` that `those` lacks, as `Type.Counter`.
fn counters_only_in(name: &str, these: &CodeType, those: &CodeType) -> Vec<String> {
    (&counters(these) - &counters(those))
        .into_iter()
        .map(|counter| format!("{name}.{counter}"))
        .collect()
}

/// A change of kind, or else of being ownable.
fn change(name: &str, old: &CodeType, new: &CodeType) -> Option<String> {
    let ownable = |kind: &CodeType| kind.ownable.unwrap_or(false);
    if old.kind != new.kind {
        Some(format!("{name} is now a {}", kind_label(&new.kind)))
    } else if ownable(old) != ownable(new) {
        let now = if ownable(new) { "now" } else { "no longer" };
        Some(format!("{name} is {now} ownable"))
    } else {
        None
    }
}

fn by_name(summary: &CodeSummary) -> BTreeMap<&str, &CodeType> {
    summary
        .types
        .iter()
        .map(|kind| (kind.name.as_str(), kind))
        .collect()
}

fn missing_from(
    these: &BTreeMap<&str, &CodeType>,
    those: &BTreeMap<&str, &CodeType>,
) -> Vec<String> {
    these
        .keys()
        .filter(|name| !those.contains_key(*name))
        .map(|name| name.to_string())
        .collect()
}

fn counters(kind: &CodeType) -> BTreeSet<&String> {
    kind.counters.iter().flatten().collect()
}

fn kind_label(kind: &str) -> String {
    kind.replace('_', " ")
}

/// How many types of each kind `summary` holds, and how many counters, such as
/// `2 documents, 1 singleton, 3 counters`.
pub fn counts(summary: &CodeSummary) -> String {
    let counters = summary.types.iter().map(|kind| counters(kind).len()).sum();
    KINDS
        .iter()
        .map(|(label, kinds)| {
            let n = summary
                .types
                .iter()
                .filter(|kind| kinds.contains(&kind.kind.as_str()))
                .count();
            (n, *label)
        })
        .chain([(counters, "counter")])
        .filter(|(n, _)| *n > 0)
        .map(|(n, label)| count(n as u64, label))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The differences as a sentence naming at most ten of them.
pub fn since(differences: &Differences) -> String {
    if differences.is_empty() {
        return "Nothing changed since the last generation".into();
    }
    let entries: Vec<(&str, String)> = [
        ("added ", &differences.added),
        ("removed ", &differences.removed),
        ("", &differences.changed),
    ]
    .into_iter()
    .flat_map(|(verb, items)| items.iter().map(move |item| (verb, plain(item))))
    .collect();
    let named = entries[..entries.len().min(NAMED)]
        .chunk_by(|a, b| a.0 == b.0)
        .map(|group| {
            let items: Vec<&str> = group.iter().map(|(_, item)| item.as_str()).collect();
            format!("{}{}", group[0].0, items.join(", "))
        })
        .collect::<Vec<_>>()
        .join("; ");
    let more = match entries.len().checked_sub(NAMED) {
        Some(hidden) if hidden > 0 => format!(", +{hidden} more"),
        _ => String::new(),
    };
    format!("Since the last generation: {named}{more}")
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn summary(types: serde_json::Value) -> CodeSummary {
        serde_json::from_value(json!({ "types": types })).unwrap()
    }

    fn gacha() -> CodeSummary {
        summary(json!([
            {"name": "Banner", "kind": "document", "ownable": false, "counters": ["Pity", "PullsToday"]},
            {"name": "Currency", "kind": "document", "ownable": true, "counters": []},
            {"name": "Settings", "kind": "singleton", "ownable": false},
            {"name": "Pulls", "kind": "player_singleton", "counters": ["FreeToday"]},
            {"name": "Drop", "kind": "component"},
            {"name": "Progress", "kind": "player_singleton"},
            {"name": "Rarity", "kind": "value_set"},
        ]))
    }

    fn file(content: &str) -> CodeFile {
        CodeFile {
            path: "GameData.g.cs".into(),
            content: content.into(),
        }
    }

    fn headed(summary: &CodeSummary) -> String {
        format!(
            "// <auto-generated>\n{HEADER}{}\n{HEADER_END}\nnamespace GameDefinitions {{}}\n",
            serde_json::to_string(summary).unwrap()
        )
    }

    #[test]
    fn counts_name_only_the_kinds_present_each_singular_or_plural() {
        assert_eq!(
            counts(&gacha()),
            "2 documents, 1 singleton, 1 component, 2 player data types, 1 value set, 3 counters"
        );
        let few = summary(json!([
            {"name": "A", "kind": "player_record"},
            {"name": "B", "kind": "player_singleton"},
            {"name": "C", "kind": "document", "ownable": false, "counters": ["X"]},
        ]));
        assert_eq!(counts(&few), "1 document, 2 player data types, 1 counter");
        assert_eq!(counts(&summary(json!([]))), "");
    }

    #[test]
    fn the_same_summary_has_no_differences() {
        let differences = differences(&gacha(), &gacha());
        assert!(differences.is_empty());
        assert_eq!(
            since(&differences),
            "Nothing changed since the last generation"
        );
    }

    #[test]
    fn differences_name_types_counters_ownership_and_kinds() {
        let old = summary(json!([
            {"name": "Banner", "kind": "document", "ownable": false, "counters": ["Pity", "Old"]},
            {"name": "Currency", "kind": "document", "ownable": false, "counters": []},
            {"name": "Settings", "kind": "singleton", "ownable": true},
            {"name": "Pulls", "kind": "player_singleton", "counters": ["FreeToday"]},
            {"name": "Drop", "kind": "document", "ownable": true, "counters": []},
            {"name": "Shard", "kind": "document", "ownable": true, "counters": ["Count"]},
        ]));
        let differences = differences(&old, &gacha());
        assert_eq!(
            serde_json::to_value(&differences).unwrap(),
            json!({
                "added": ["Banner.PullsToday", "Progress", "Rarity"],
                "removed": ["Banner.Old", "Shard"],
                "changed": [
                    "Currency is now ownable",
                    "Drop is now a component",
                    "Settings is no longer ownable",
                ],
            })
        );
        assert_eq!(
            since(&differences),
            "Since the last generation: added Banner.PullsToday, Progress, Rarity; removed \
             Banner.Old, Shard; Currency is now ownable, Drop is now a component, Settings is no \
             longer ownable"
        );
    }

    #[test]
    fn at_most_ten_differences_are_named() {
        let old = summary(json!([]));
        let new = summary(json!(
            (1..=13)
                .map(|n| json!({"name": format!("T{n:02}"), "kind": "component"}))
                .collect::<Vec<_>>()
        ));
        assert_eq!(
            since(&differences(&old, &new)),
            "Since the last generation: added T01, T02, T03, T04, T05, T06, T07, T08, T09, T10, \
             +3 more"
        );
    }

    #[test]
    fn the_previous_summary_is_the_first_header_line_of_an_existing_file() {
        let old = summary(json!([{"name": "Shard", "kind": "component"}]));
        let new = gacha();
        let files = [file("class Hero {}"), file(&headed(&new))];
        let since = |existing: &[Option<&str>]| {
            let existing: Vec<Option<Vec<u8>>> = existing
                .iter()
                .map(|bytes| bytes.map(|bytes| bytes.as_bytes().to_vec()))
                .collect();
            since_last(&files, &existing, &new)
        };

        assert_eq!(since(&[None, None]), None);
        assert_eq!(since(&[Some("class Hero {}"), None]), None);
        assert_eq!(
            since(&[Some("class Hero {}"), Some(&headed(&new))]),
            Some(Differences::default())
        );
        let changed = since(&[None, Some(&headed(&old))]).unwrap();
        assert_eq!(changed.removed, ["Shard"]);

        let late = format!(
            "{HEADER_END}\n{HEADER}{}\n",
            serde_json::to_string(&old).unwrap()
        );
        assert_eq!(since(&[None, Some(&late)]), None);
        let indented = format!("  {HEADER}{}\n", serde_json::to_string(&old).unwrap());
        assert_eq!(since(&[None, Some(&indented)]), None);
        assert_eq!(since(&[None, Some("// Summary: {broken\n")]), None);
    }
}
