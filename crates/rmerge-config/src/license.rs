use std::fs;
use std::path::Path;

use compact_str::CompactString;
use rmerge_pms::dep::{DepNode, parse_token_expr};
use rustc_hash::{FxHashMap, FxHashSet};

/// Loaded Gentoo GLEP 23 `profiles/license_groups` definitions (e.g. `@FREE`, `@OSI-APPROVED`).
#[derive(Debug, Clone, Default)]
pub struct LicenseGroups {
    groups: FxHashMap<CompactString, Vec<CompactString>>,
}

impl LicenseGroups {
    pub fn load(path: &Path) -> Self {
        let Ok(raw) = fs::read_to_string(path) else {
            return Self::default();
        };
        let mut groups = FxHashMap::default();
        for line in raw.lines() {
            let line = line.split('#').next().unwrap_or("").trim();
            if line.is_empty() {
                continue;
            }
            let mut parts = line.split_whitespace();
            let Some(name) = parts.next() else {
                continue;
            };
            let members: Vec<CompactString> = parts.map(CompactString::new).collect();
            groups.insert(CompactString::new(name), members);
        }
        Self { groups }
    }

    /// Evaluates whether a single license name is accepted by `tokens` (handling `*`, `-*`,
    /// `@GROUP`, `-@GROUP`, and explicit license names).
    pub fn is_single_accepted(&self, license: &str, tokens: &[CompactString]) -> bool {
        let mut accepted = false;
        for tok in tokens {
            if tok == "*" {
                accepted = true;
            } else if tok == "-*" {
                accepted = false;
            } else if let Some(neg) = tok.strip_prefix('-') {
                if let Some(group) = neg.strip_prefix('@') {
                    if self.group_contains(group, license) {
                        accepted = false;
                    }
                } else if neg == license {
                    accepted = false;
                }
            } else if let Some(group) = tok.strip_prefix('@') {
                if self.group_contains(group, license) {
                    accepted = true;
                }
            } else if tok == license {
                accepted = true;
            }
        }
        accepted
    }

    /// Evaluates a full PMS `LICENSE` expression (including `|| ( ... )` and `use? ( ... )`).
    pub fn is_expr_accepted<F>(
        &self,
        expr: &str,
        tokens: &[CompactString],
        is_use_enabled: F,
    ) -> bool
    where
        F: Fn(&str) -> bool + Copy,
    {
        if expr.trim().is_empty() {
            return true;
        }
        // Fast path for the most common `ACCEPT_LICENSE="*"` config.
        if tokens.last().is_some_and(|t| t == "*") {
            return true;
        }
        let Ok(ast) = parse_token_expr(expr) else {
            return true;
        };
        ast.iter()
            .all(|n| self.eval_node(n, tokens, is_use_enabled))
    }

    fn eval_node<F>(
        &self,
        node: &DepNode<CompactString>,
        tokens: &[CompactString],
        is_use_enabled: F,
    ) -> bool
    where
        F: Fn(&str) -> bool + Copy,
    {
        match node {
            DepNode::Item(lic) => self.is_single_accepted(lic, tokens),
            DepNode::AllOf(v) => v.iter().all(|n| self.eval_node(n, tokens, is_use_enabled)),
            DepNode::AnyOf(v) | DepNode::ExactlyOne(v) | DepNode::AtMostOne(v) => {
                v.iter().any(|n| self.eval_node(n, tokens, is_use_enabled))
            }
            DepNode::UseCond {
                flag,
                negated,
                children,
            } => {
                if is_use_enabled(flag) == *negated {
                    true
                } else {
                    children
                        .iter()
                        .all(|n| self.eval_node(n, tokens, is_use_enabled))
                }
            }
        }
    }

    fn group_contains(&self, group_name: &str, license: &str) -> bool {
        let mut visited = FxHashSet::default();
        self.group_contains_rec(group_name, license, &mut visited)
    }

    fn group_contains_rec(
        &self,
        group_name: &str,
        license: &str,
        visited: &mut FxHashSet<String>,
    ) -> bool {
        if !visited.insert(group_name.to_owned()) {
            return false;
        }
        let Some(members) = self.groups.get(group_name) else {
            return false;
        };
        for m in members {
            if let Some(sub) = m.strip_prefix('@') {
                if self.group_contains_rec(sub, license, visited) {
                    return true;
                }
            } else if m == license {
                return true;
            }
        }
        false
    }
}

/// Loads `${repo}/profiles/thirdpartymirrors` (`<name> <url1> <url2> ...`).
pub fn load_thirdparty_mirrors(path: &Path) -> FxHashMap<CompactString, Vec<String>> {
    let mut map = FxHashMap::default();
    let Ok(raw) = fs::read_to_string(path) else {
        return map;
    };
    for line in raw.lines() {
        let line = line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let mut parts = line.split_whitespace();
        let Some(name) = parts.next() else {
            continue;
        };
        let urls: Vec<String> = parts
            .filter(|u| u.starts_with("https://") || u.starts_with("http://"))
            .map(ToOwned::to_owned)
            .collect();
        if !urls.is_empty() {
            map.insert(CompactString::new(name), urls);
        }
    }
    map
}
