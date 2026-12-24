use compact_str::CompactString;
use rkyv::{Archive, Deserialize, Serialize};

use crate::{Atom, PmsError};

/// Generic recursive PMS dependency/specification AST node (PMS Section 8.2).
#[derive(Debug, Clone, PartialEq, Eq, Archive, Serialize, Deserialize)]
pub enum DepNode<T> {
    Item(T),
    AllOf(Vec<Self>),
    AnyOf(Vec<Self>),
    ExactlyOne(Vec<Self>),
    AtMostOne(Vec<Self>),
    UseCond {
        flag: CompactString,
        negated: bool,
        children: Vec<Self>,
    },
}

pub type DepExpr = Vec<DepNode<Atom>>;
pub type ReqUseExpr = Vec<DepNode<ReqUseFlag>>;
pub type SrcUriExpr = Vec<DepNode<SrcUriEntry>>;

/// Leaf inside `REQUIRED_USE` (`foo` or `!foo`).
#[derive(Debug, Clone, PartialEq, Eq, Archive, Serialize, Deserialize)]
pub struct ReqUseFlag {
    pub flag: CompactString,
    pub negated: bool,
}

/// Leaf inside `SRC_URI` (`https://example.org/a.tar.xz` with optional `-> b.tar.xz`).
#[derive(Debug, Clone, PartialEq, Eq, Archive, Serialize, Deserialize)]
pub struct SrcUriEntry {
    pub url: String,
    pub filename: CompactString,
}

/// Parses `DEPEND` / `RDEPEND` / `BDEPEND` / `IDEPEND` / `PDEPEND`.
pub fn parse_dep_expr(input: &str) -> Result<DepExpr, PmsError> {
    parse_expr_with(input, str::parse::<Atom>)
}

/// Parses `REQUIRED_USE`.
pub fn parse_req_use(input: &str) -> Result<ReqUseExpr, PmsError> {
    parse_expr_with(input, |tok| {
        let (negated, flag) = match tok.strip_prefix('!') {
            Some(rest) => (true, rest),
            None => (false, tok),
        };
        if flag.is_empty() {
            return Err(PmsError::InvalidDepExpr(tok.to_owned()));
        }
        Ok(ReqUseFlag {
            flag: CompactString::new(flag),
            negated,
        })
    })
}

/// Parses `LICENSE`, `RESTRICT`, `PROPERTIES`, or any whitespace-separated token expression.
pub fn parse_token_expr(input: &str) -> Result<Vec<DepNode<CompactString>>, PmsError> {
    parse_expr_with(input, |tok| Ok(CompactString::new(tok)))
}

/// Parses `SRC_URI` including `url -> renamed_filename` syntax.
pub fn parse_src_uri(input: &str) -> Result<SrcUriExpr, PmsError> {
    let tokens: Vec<&str> = input.split_whitespace().collect();
    let mut pos = 0;
    parse_src_uri_group(&tokens, &mut pos, false)
}

fn parse_src_uri_group(
    tokens: &[&str],
    pos: &mut usize,
    expect_close: bool,
) -> Result<SrcUriExpr, PmsError> {
    let mut nodes = Vec::new();
    while *pos < tokens.len() {
        let tok = tokens[*pos];
        if tok == ")" {
            if expect_close {
                *pos += 1;
                return Ok(nodes);
            }
            return Err(PmsError::InvalidDepExpr("unexpected ')'".to_owned()));
        }
        *pos += 1;
        if let Some(node) = try_parse_group_prefix(tok, tokens, pos, parse_src_uri_group)? {
            nodes.push(node);
            continue;
        }
        // Check for optional `-> filename`
        let filename = if *pos + 1 < tokens.len() && tokens[*pos] == "->" {
            let renamed = tokens[*pos + 1];
            *pos += 2;
            CompactString::new(renamed)
        } else {
            let name = tok.rsplit('/').next().unwrap_or(tok);
            CompactString::new(name)
        };
        nodes.push(DepNode::Item(SrcUriEntry {
            url: tok.to_owned(),
            filename,
        }));
    }
    if expect_close {
        return Err(PmsError::InvalidDepExpr("unclosed '('".to_owned()));
    }
    Ok(nodes)
}

fn parse_expr_with<T, F>(input: &str, parse_leaf: F) -> Result<Vec<DepNode<T>>, PmsError>
where
    F: Fn(&str) -> Result<T, PmsError> + Copy,
{
    let tokens: Vec<&str> = input.split_whitespace().collect();
    let mut pos = 0;
    parse_group(&tokens, &mut pos, false, parse_leaf)
}

fn parse_group<T, F>(
    tokens: &[&str],
    pos: &mut usize,
    expect_close: bool,
    parse_leaf: F,
) -> Result<Vec<DepNode<T>>, PmsError>
where
    F: Fn(&str) -> Result<T, PmsError> + Copy,
{
    let mut nodes = Vec::new();
    while *pos < tokens.len() {
        let tok = tokens[*pos];
        if tok == ")" {
            if expect_close {
                *pos += 1;
                return Ok(nodes);
            }
            return Err(PmsError::InvalidDepExpr("unexpected ')'".to_owned()));
        }
        *pos += 1;

        match tok {
            "(" => {
                let inner = parse_group(tokens, pos, true, parse_leaf)?;
                nodes.push(DepNode::AllOf(inner));
            }
            "||" => {
                expect_open(tokens, pos)?;
                let inner = parse_group(tokens, pos, true, parse_leaf)?;
                nodes.push(DepNode::AnyOf(inner));
            }
            "^^" => {
                expect_open(tokens, pos)?;
                let inner = parse_group(tokens, pos, true, parse_leaf)?;
                nodes.push(DepNode::ExactlyOne(inner));
            }
            "??" => {
                expect_open(tokens, pos)?;
                let inner = parse_group(tokens, pos, true, parse_leaf)?;
                nodes.push(DepNode::AtMostOne(inner));
            }
            t if t.ends_with('?') && *pos < tokens.len() && tokens[*pos] == "(" => {
                *pos += 1;
                let (negated, flag) = match t[..t.len() - 1].strip_prefix('!') {
                    Some(rest) => (true, rest),
                    None => (false, &t[..t.len() - 1]),
                };
                if flag.is_empty() {
                    return Err(PmsError::InvalidDepExpr(t.to_owned()));
                }
                let children = parse_group(tokens, pos, true, parse_leaf)?;
                nodes.push(DepNode::UseCond {
                    flag: CompactString::new(flag),
                    negated,
                    children,
                });
            }
            leaf => {
                nodes.push(DepNode::Item(parse_leaf(leaf)?));
            }
        }
    }
    if expect_close {
        return Err(PmsError::InvalidDepExpr("unclosed '('".to_owned()));
    }
    Ok(nodes)
}

type GroupParser<T> = fn(&[&str], &mut usize, bool) -> Result<Vec<DepNode<T>>, PmsError>;

fn try_parse_group_prefix<T>(
    tok: &str,
    tokens: &[&str],
    pos: &mut usize,
    recurse: GroupParser<T>,
) -> Result<Option<DepNode<T>>, PmsError> {
    match tok {
        "(" => Ok(Some(DepNode::AllOf(recurse(tokens, pos, true)?))),
        "||" => {
            expect_open(tokens, pos)?;
            Ok(Some(DepNode::AnyOf(recurse(tokens, pos, true)?)))
        }
        "^^" => {
            expect_open(tokens, pos)?;
            Ok(Some(DepNode::ExactlyOne(recurse(tokens, pos, true)?)))
        }
        "??" => {
            expect_open(tokens, pos)?;
            Ok(Some(DepNode::AtMostOne(recurse(tokens, pos, true)?)))
        }
        t if t.ends_with('?') && *pos < tokens.len() && tokens[*pos] == "(" => {
            *pos += 1;
            let (negated, flag) = match t[..t.len() - 1].strip_prefix('!') {
                Some(rest) => (true, rest),
                None => (false, &t[..t.len() - 1]),
            };
            if flag.is_empty() {
                return Err(PmsError::InvalidDepExpr(t.to_owned()));
            }
            let children = recurse(tokens, pos, true)?;
            Ok(Some(DepNode::UseCond {
                flag: CompactString::new(flag),
                negated,
                children,
            }))
        }
        _ => Ok(None),
    }
}

fn expect_open(tokens: &[&str], pos: &mut usize) -> Result<(), PmsError> {
    if *pos < tokens.len() && tokens[*pos] == "(" {
        *pos += 1;
        Ok(())
    } else {
        Err(PmsError::InvalidDepExpr(
            "expected '(' after operator".to_owned(),
        ))
    }
}

/// Evaluates `REQUIRED_USE` against an active USE flag predicate.
pub fn eval_required_use<F>(nodes: &[DepNode<ReqUseFlag>], is_enabled: F) -> bool
where
    F: Fn(&str) -> bool + Copy,
{
    nodes.iter().all(|n| eval_req_node(n, is_enabled))
}

fn eval_req_node<F>(node: &DepNode<ReqUseFlag>, is_enabled: F) -> bool
where
    F: Fn(&str) -> bool + Copy,
{
    match node {
        DepNode::Item(f) => is_enabled(&f.flag) != f.negated,
        DepNode::AllOf(v) => v.iter().all(|n| eval_req_node(n, is_enabled)),
        DepNode::AnyOf(v) => v.iter().any(|n| eval_req_node(n, is_enabled)),
        DepNode::ExactlyOne(v) => v.iter().filter(|n| eval_req_node(n, is_enabled)).count() == 1,
        DepNode::AtMostOne(v) => v.iter().filter(|n| eval_req_node(n, is_enabled)).count() <= 1,
        DepNode::UseCond {
            flag,
            negated,
            children,
        } => {
            if is_enabled(flag) == *negated {
                true
            } else {
                children.iter().all(|n| eval_req_node(n, is_enabled))
            }
        }
    }
}

/// Evaluates conditional branches of a `DepNode` tree, flattening active items
/// (for `AnyOf` groups, callers can inspect the tree or use `collect_active_nodes`).
pub fn flatten_active_items<'a, T, F>(nodes: &'a [DepNode<T>], is_enabled: F, out: &mut Vec<&'a T>)
where
    F: Fn(&str) -> bool + Copy,
{
    for node in nodes {
        match node {
            DepNode::Item(item) => out.push(item),
            DepNode::AllOf(v)
            | DepNode::AnyOf(v)
            | DepNode::ExactlyOne(v)
            | DepNode::AtMostOne(v) => {
                flatten_active_items(v, is_enabled, out);
            }
            DepNode::UseCond {
                flag,
                negated,
                children,
            } => {
                if is_enabled(flag) != *negated {
                    flatten_active_items(children, is_enabled, out);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_nested_dep_and_required_use() {
        let expr = parse_dep_expr(
            "dev-libs/glib:2 systemd? ( >=sys-apps/systemd-186:0= ) || ( dev-lang/python:3.14 dev-lang/python:3.13 )",
        )
        .unwrap();
        assert_eq!(expr.len(), 3);

        let req = parse_req_use("^^ ( elogind systemd ) doc? ( !minimal )").unwrap();
        assert!(eval_required_use(&req, |f| f == "systemd"));
        assert!(!eval_required_use(&req, |f| matches!(
            f,
            "elogind" | "systemd"
        )));
        assert!(!eval_required_use(&req, |f| matches!(
            f,
            "systemd" | "doc" | "minimal"
        )));
    }

    #[test]
    fn parse_src_uri_with_rename() {
        let uri = parse_src_uri(
            "https://example.org/v1.tar.gz -> foo-1.tar.gz doc? ( https://example.org/doc.tar.xz )",
        )
        .unwrap();
        assert_eq!(uri.len(), 2);
        let mut active = Vec::new();
        flatten_active_items(&uri, |f| f == "doc", &mut active);
        assert_eq!(active[0].filename, "foo-1.tar.gz");
        assert_eq!(active[1].filename, "doc.tar.xz");
    }
}
