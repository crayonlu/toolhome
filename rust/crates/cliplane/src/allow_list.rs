//! Prefix matching over an argv array. `*` matches exactly one token.
//!
//! Deny rules always win. An empty allow list means the entry is explicitly
//! trusted, which is the same decision the Market makes for home-stdio entries.

use toolhome_store::AllowList;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AllowVerdict {
    Allow,
    Deny(String),
}

pub fn evaluate_allow_list(argv: &[String], rules: &AllowList) -> AllowVerdict {
    for rule in &rules.deny {
        if matches(rule, argv) {
            return AllowVerdict::Deny(format!("argv matches deny rule: {}", rule.join(" ")));
        }
    }
    if !rules.allow.is_empty() && !rules.allow.iter().any(|rule| matches(rule, argv)) {
        return AllowVerdict::Deny("argv does not match any allow rule".to_string());
    }
    AllowVerdict::Allow
}

fn matches(rule: &[String], argv: &[String]) -> bool {
    argv.len() >= rule.len()
        && rule
            .iter()
            .zip(argv)
            .all(|(expected, actual)| expected == "*" || expected == actual)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rules(allow: &[&[&str]], deny: &[&[&str]]) -> AllowList {
        AllowList {
            allow: allow
                .iter()
                .map(|rule| rule.iter().map(|part| part.to_string()).collect())
                .collect(),
            deny: deny
                .iter()
                .map(|rule| rule.iter().map(|part| part.to_string()).collect())
                .collect(),
        }
    }

    fn argv(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|part| part.to_string()).collect()
    }

    #[test]
    fn accepts_a_prefix_rule() {
        let list = rules(&[&["issue", "list"]], &[]);
        assert_eq!(
            evaluate_allow_list(&argv(&["issue", "list", "--limit", "5"]), &list),
            AllowVerdict::Allow
        );
    }

    #[test]
    fn star_matches_exactly_one_token() {
        let list = rules(&[&["scrape", "*"]], &[]);
        assert_eq!(
            evaluate_allow_list(&argv(&["scrape", "https://x.test"]), &list),
            AllowVerdict::Allow
        );
        // Rules are prefixes, so trailing argv tokens remain allowed.
        assert_eq!(
            evaluate_allow_list(&argv(&["scrape", "a", "b"]), &list),
            AllowVerdict::Allow
        );
        assert_eq!(
            evaluate_allow_list(&argv(&["scrape"]), &list),
            AllowVerdict::Deny("argv does not match any allow rule".to_string())
        );
    }

    #[test]
    fn deny_wins_over_allow() {
        let list = rules(&[&["config", "*"]], &[&["config", "set"]]);
        assert!(matches!(
            evaluate_allow_list(&argv(&["config", "set", "x"]), &list),
            AllowVerdict::Deny(_)
        ));
    }

    #[test]
    fn an_empty_allow_list_trusts_everything() {
        let list = rules(&[], &[]);
        assert_eq!(
            evaluate_allow_list(&argv(&["anything"]), &list),
            AllowVerdict::Allow
        );
    }
}
