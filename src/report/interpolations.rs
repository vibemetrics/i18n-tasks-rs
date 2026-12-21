//! The two interpolation checks. Both share one scanner.
//!
//! ref: lib/i18n/tasks/interpolations.rb
//!
//! Blocker B2: the gem's `/(?<!%)%{[^}]+}/` needs a negative lookbehind, which
//! the `regex` crate does not have, so the scan is hand-rolled over the bytes.

use super::{KeyRow, Outcome, Reason, render_table};
use crate::config::{Config, IgnoreType};
use crate::data::load::{LocaleTree, Store, Value};
use crate::plural::{EXPLICIT_0_1, explicit_forms_optional, one_counts};
use serde::Serialize;
use std::collections::BTreeSet;

const COUNT: &str = "%{count}";

/// `I18n.reserved_keys_pattern`, as a static list.
///
/// The `i18n` gem is not a dependency, so the 15 names are inlined.
pub const RESERVED_KEYS: &[&str] = &[
    "cascade",
    "deep_interpolation",
    "skip_interpolation",
    "default",
    "exception_handler",
    "fallback",
    "fallback_in_progress",
    "fallback_original_locale",
    "format",
    "object",
    "raise",
    "resolve",
    "scope",
    "separator",
    "throw",
];

/// Every `%{...}` in `value`, as the full match including the braces.
///
/// `%%{scope}` is an escaped `%` followed by a literal `{scope}`, so it must not
/// match. That is the negative lookbehind in `/(?<!%)%{[^}]+}/`.
pub fn variables(value: &str) -> Vec<&str> {
    let b = value.as_bytes();
    let mut out = Vec::new();
    let mut i = 0usize;
    while i + 2 < b.len() {
        if b[i] == b'%' && (i == 0 || b[i - 1] != b'%') && b[i + 1] == b'{' {
            // `[^}]+` needs at least one character.
            if let Some(rel) = b[i + 2..].iter().position(|&c| c == b'}')
                && rel > 0
            {
                let end = i + 2 + rel + 1;
                out.push(&value[i..end]);
                i = end;
                continue;
            }
        }
        i += 1;
    }
    out
}

/// The variable name inside `%{name}`.
pub fn variable_name(matched: &str) -> &str {
    matched
        .trim_start_matches('%')
        .trim_start_matches('{')
        .trim_end_matches('}')
}

#[derive(Debug, Serialize)]
pub struct InterpolationReport {
    pub rows: Vec<KeyRow>,
    title: String,
}

impl InterpolationReport {
    pub fn outcome(&self) -> Outcome {
        Outcome::of(!self.rows.is_empty())
    }

    pub fn to_text(&self) -> String {
        let rows: Vec<Vec<String>> = self
            .rows
            .iter()
            .map(|r| vec![r.locale.clone(), r.key.clone(), r.details()])
            .collect();
        render_table(&self.title, &["Locale", "Key", "Detail"], &rows)
    }
}

/// Compares the variable set per key, base locale against each other locale.
/// The `one` of a base plural, and a `"0"` or `"1"` that the base does not
/// have, follow the locale's plural rule instead (accepted diff 36).
///
/// ref: interpolations.rb#inconsistent_interpolations
pub fn inconsistent(cfg: &Config, store: &Store, locales: &[String]) -> InterpolationReport {
    let base = &store.base_locale;
    let ignore = cfg.ignore_patterns(IgnoreType::InconsistentInterpolations, None);
    let mut rows = Vec::new();
    let Some(base_tree) = store.tree(base) else {
        return InterpolationReport {
            rows,
            title: "Inconsistent interpolations".into(),
        };
    };
    let others: Vec<(&String, &LocaleTree)> = locales
        .iter()
        .filter(|l| *l != base)
        .filter_map(|l| Some((l, store.tree(l)?)))
        .collect();
    let mut check = |key: &str, fault: &dyn Fn(&str, &LocaleTree, &Vars) -> Option<Fault>| {
        if ignore.is_match(key) {
            return;
        }
        for (locale, tree) in &others {
            let Some(value) = string_at(tree, key) else {
                continue;
            };
            let vars = variable_set(value);
            if let Some(fault) = fault(locale, tree, &vars) {
                rows.push(KeyRow {
                    locale: (*locale).clone(),
                    key: key.to_string(),
                    value: Some(value.to_string()),
                    reason: Some(Reason::Interpolations {
                        variables: owned(&vars),
                        base_locale: base.clone(),
                        base_form: fault.base_form,
                        base_variables: fault.base_variables,
                        one_counts: fault.counts,
                    }),
                });
            }
        }
    };
    for leaf in base_tree.sorted_keys() {
        let Some(value) = string_at(base_tree, &leaf.key) else {
            continue;
        };
        let (node, form) = leaf.key.rsplit_once('.').unwrap_or(("", &leaf.key));
        let plural = BasePlural::at(base_tree, node);
        match (&plural, form) {
            (Some(plural), "one") => {
                check(&leaf.key, &|locale, tree, vars| {
                    plural.fault(vars, counts_of_one(locale, tree, node))
                });
            }
            _ => {
                let base_vars = variable_set(value);
                check(&leaf.key, &|_, _, vars| {
                    (*vars != base_vars).then(|| Fault {
                        base_form: None,
                        base_variables: owned(&base_vars),
                        counts: Vec::new(),
                    })
                });
            }
        }
        if let (Some(plural), "other") = (&plural, form) {
            for (count, form) in (0..).zip(EXPLICIT_0_1) {
                let key = format!("{node}.{form}");
                if base_tree.has_key(&key) {
                    continue;
                }
                check(&key, &|_, tree, vars| {
                    explicit_forms_optional(node, base_tree, tree)
                        .then(|| plural.fault(vars, vec![count]))
                        .flatten()
                });
            }
        }
    }
    // Stable, so the locales of one key keep their order.
    rows.sort_by(|a, b| a.key.cmp(&b.key));
    InterpolationReport {
        rows,
        title: "Inconsistent interpolations".into(),
    }
}

type Vars<'a> = BTreeSet<&'a str>;

struct Fault {
    base_form: Option<&'static str>,
    base_variables: Vec<String>,
    counts: Vec<u32>,
}

/// The variables of a base plural node that has a `one` and an `other`.
struct BasePlural<'a> {
    zero: Option<Vars<'a>>,
    one: Vars<'a>,
    other: Vars<'a>,
}

impl<'a> BasePlural<'a> {
    fn at(tree: &'a LocaleTree, node: &str) -> Option<Self> {
        if !tree.is_plural_node(node) {
            return None;
        }
        let form = |form: &str| string_at(tree, &format!("{node}.{form}")).map(variable_set);
        Some(Self {
            zero: form("zero"),
            one: form("one")?,
            other: form("other")?,
        })
    }

    /// Why a form with `vars` cannot stand for `counts`.
    ///
    /// A form that names only 0 or only 1 may leave `%{count}` to the grammar.
    /// Any other stands where the base locale says `other`: also a lone 101 in
    /// `counts`, which stands for 201, 301, … too.
    fn fault(&self, vars: &Vars, counts: Vec<u32>) -> Option<Fault> {
        let (base_form, base_vars) = match counts[..] {
            [] => return None,
            [1] => ("one", &self.one),
            _ => ("other", &self.other),
        };
        let without_count = || base_vars.iter().filter(|v| **v != COUNT);
        let accepted = *vars == self.other
            || vars == base_vars
            || counts == [0] && self.zero.as_ref() == Some(vars)
            || matches!(counts[..], [0 | 1]) && vars.iter().eq(without_count());
        (!accepted).then(|| Fault {
            base_form: Some(base_form),
            base_variables: owned(base_vars),
            counts,
        })
    }
}

/// i18n answers a count of 0 from a `zero` form, even an empty one, and a count
/// of 0 or 1 from a `"0"` or `"1"` that is not empty or false, before it asks
/// the plural rule. It marks the `zero` shortcut as deprecated (ruby-i18n#629); if i18n
/// removes it, `zero` must go from here too.
fn counts_of_one(locale: &str, tree: &LocaleTree, node: &str) -> Vec<u32> {
    let explicit = |form: &str| {
        tree.get(&format!("{node}.{form}"))
            .is_some_and(|leaf| !matches!(leaf.value, Value::Nil | Value::Bool(false)))
    };
    let mut counts = one_counts(locale);
    if tree.has_key(&format!("{node}.zero")) || explicit("0") {
        counts.retain(|&n| n != 0);
    }
    // A `one` that no count reaches any more is still held to the number 1.
    if counts != [1] && explicit("1") {
        counts.retain(|&n| n != 1);
    }
    counts
}

fn string_at<'a>(tree: &'a LocaleTree, key: &str) -> Option<&'a str> {
    match &tree.get(key)?.value {
        Value::Str(_) => tree.get(key)?.value.as_str(),
        _ => None,
    }
}

fn variable_set(value: &str) -> BTreeSet<&str> {
    variables(value).into_iter().collect()
}

/// Values whose variables hit the reserved name list.
///
/// ref: interpolations.rb#reserved_interpolations
pub fn reserved(store: &Store, locales: &[String]) -> InterpolationReport {
    let mut rows = Vec::new();
    for locale in locales {
        let Some(tree) = store.tree(locale) else {
            continue;
        };
        for leaf in tree.sorted_keys() {
            let Some(value) = leaf.value.as_str() else {
                continue;
            };
            if !matches!(leaf.value, crate::data::load::Value::Str(_)) {
                continue;
            }
            let hits: Vec<&str> = variables(value)
                .into_iter()
                .map(variable_name)
                .filter(|n| RESERVED_KEYS.contains(n))
                .collect();
            if hits.is_empty() {
                continue;
            }
            rows.push(KeyRow {
                locale: locale.clone(),
                key: leaf.key.clone(),
                value: Some(value.to_string()),
                reason: Some(Reason::Reserved {
                    names: hits.iter().map(ToString::to_string).collect(),
                }),
            });
        }
    }
    InterpolationReport {
        rows,
        title: "Reserved interpolations".into(),
    }
}

/// The set as an owned, sorted list. `BTreeSet` already orders it, and the
/// text report joins it in that order.
fn owned(set: &BTreeSet<&str>) -> Vec<String> {
    set.iter().map(|v| (*v).to_string()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_variables() {
        assert_eq!(variables("Hello %{name}!"), vec!["%{name}"]);
        assert_eq!(variables("%{a} and %{b}"), vec!["%{a}", "%{b}"]);
        assert_eq!(variables("no variables"), Vec::<&str>::new());
    }

    #[test]
    fn escaped_percent_does_not_match() {
        // `%%{scope}` is an escaped percent, so it is not an interpolation.
        assert_eq!(variables("%%{scope}"), Vec::<&str>::new());
        assert_eq!(variables("100%%{a}"), Vec::<&str>::new());
        assert_eq!(variables("%{a}%%{b}"), vec!["%{a}"]);
    }

    #[test]
    fn empty_braces_do_not_match() {
        assert_eq!(variables("%{}"), Vec::<&str>::new());
    }

    #[test]
    fn reserved_names_are_recognised() {
        let names: Vec<&str> = variables("%{scope} %{name} %{format}")
            .into_iter()
            .map(variable_name)
            .filter(|n| RESERVED_KEYS.contains(n))
            .collect();
        assert_eq!(names, vec!["scope", "format"]);
        assert_eq!(RESERVED_KEYS.len(), 15);
    }
}
