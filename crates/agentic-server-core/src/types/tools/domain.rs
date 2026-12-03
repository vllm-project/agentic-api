//! Domain lists shared by the web tools' declaration parameters.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// `allowed_domains` / `blocked_domains` of a `web_search` or `web_fetch`
/// declaration: the hosts a tool may reach, or must not.
///
/// This is the wire shape of the Responses `web_search` tool's `filters`
/// field; the Messages adapter reads the Anthropic top-level fields into the
/// same type. How the lists are validated and matched is the tool layer's
/// shared domain policy, not a property of either tool.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct DomainFilters {
    pub allowed_domains: Option<Vec<String>>,
    pub blocked_domains: Option<Vec<String>>,
}

impl DomainFilters {
    /// One declared domain list: an array of strings, or `None` for any other JSON value.
    pub(crate) fn list(value: &Value) -> Option<Vec<String>> {
        Vec::<String>::deserialize(value).ok()
    }

    /// The filters for a declaration's two lists, or `None` when it declares neither. A
    /// declared empty list is kept.
    pub(crate) fn from_lists(
        allowed_domains: Option<Vec<String>>,
        blocked_domains: Option<Vec<String>>,
    ) -> Option<Self> {
        (allowed_domains.is_some() || blocked_domains.is_some()).then_some(Self {
            allowed_domains,
            blocked_domains,
        })
    }

    /// Both lists hold entries, which the shared rule forbids: a declaration
    /// may allow some domains or block some, not both.
    pub(crate) fn has_both_lists(&self) -> bool {
        let has_entries = |list: Option<&Vec<String>>| list.is_some_and(|list| !list.is_empty());
        has_entries(self.allowed_domains.as_ref()) && has_entries(self.blocked_domains.as_ref())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn list_reads_only_an_array_of_strings() {
        for (value, expected) in [
            (json!(["example.com"]), Some(vec!["example.com".to_owned()])),
            (json!([]), Some(Vec::new())),
            (json!(null), None),
            (json!("example.com"), None),
            (json!([1]), None),
            (json!(["example.com", null]), None),
            (json!({"example.com": true}), None),
        ] {
            assert_eq!(DomainFilters::list(&value), expected, "{value}");
        }
    }

    #[test]
    fn from_lists_keeps_a_declared_empty_list() {
        assert!(DomainFilters::from_lists(None, None).is_none());
        let filters = DomainFilters::from_lists(Some(Vec::new()), None).expect("a declared list");
        assert_eq!(filters.allowed_domains, Some(Vec::new()));
        assert!(filters.blocked_domains.is_none());
    }

    #[test]
    fn both_lists_count_only_when_each_has_entries() {
        let lists = |allowed: Option<&[&str]>, blocked: Option<&[&str]>| DomainFilters {
            allowed_domains: allowed.map(|list| list.iter().map(|entry| (*entry).to_owned()).collect()),
            blocked_domains: blocked.map(|list| list.iter().map(|entry| (*entry).to_owned()).collect()),
        };
        assert!(lists(Some(&["a.example"]), Some(&["b.example"])).has_both_lists());
        assert!(!lists(Some(&["a.example"]), Some(&[])).has_both_lists());
        assert!(!lists(Some(&[]), Some(&["b.example"])).has_both_lists());
        assert!(!lists(Some(&["a.example"]), None).has_both_lists());
        assert!(!lists(None, None).has_both_lists());
    }
}
