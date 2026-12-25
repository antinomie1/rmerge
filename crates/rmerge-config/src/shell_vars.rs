use std::collections::HashMap;
use std::fs;
use std::hash::BuildHasher;
use std::path::Path;

use crate::ConfigError;

/// Incremental Portage variables that accumulate across configuration layers
/// (`make.globals` -> profile `make.defaults` -> `make.conf` -> process environment),
/// while still following normal shell overwrite semantics within a single file.
const INCREMENTAL_VARS: &[&str] = &[
    "USE",
    "USE_EXPAND",
    "USE_EXPAND_HIDDEN",
    "USE_EXPAND_IMPLICIT",
    "USE_EXPAND_UNPREFIXED",
    "ACCEPT_KEYWORDS",
    "ACCEPT_LICENSE",
    "ACCEPT_PROPERTIES",
    "ACCEPT_RESTRICT",
    "FEATURES",
    "INSTALL_MASK",
    "CONFIG_PROTECT",
    "CONFIG_PROTECT_MASK",
    "COLLISION_IGNORE",
    "UNINSTALL_IGNORE",
    "IUSE_IMPLICIT",
    "PROFILE_ONLY_VARIABLES",
    "ENV_UNSET",
];

/// Parses a `make.conf` or `make.defaults` file into `vars` using standard shell
/// assignment semantics (later assignments in the same file overwrite earlier ones).
pub fn load_file_into<S: BuildHasher>(
    path: &Path,
    vars: &mut HashMap<String, String, S>,
) -> Result<(), ConfigError> {
    if path.is_dir() {
        let mut entries: Vec<std::path::PathBuf> = fs::read_dir(path)
            .map_err(|source| ConfigError::Io {
                path: path.to_path_buf(),
                source,
            })?
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| {
                let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
                p.is_file() && !name.starts_with('.') && !name.ends_with('~')
            })
            .collect();
        entries.sort();
        for entry in entries {
            load_file_into(&entry, vars)?;
        }
        return Ok(());
    }
    let raw = fs::read_to_string(path).map_err(|source| ConfigError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    parse_str_into(&raw, path.parent(), vars, false)
}

/// Loads a configuration layer (`make.globals`, profile `make.defaults`, or `make.conf`)
/// into `vars`: within the file, later assignments overwrite earlier ones (standard shell
/// semantics), and at the layer boundary Portage `INCREMENTAL_VARS` accumulate over prior layers.
pub fn load_profile_defaults_into<S: BuildHasher>(
    path: &Path,
    vars: &mut HashMap<String, String, S>,
) -> Result<(), ConfigError> {
    if path.is_dir() {
        let mut entries: Vec<std::path::PathBuf> = fs::read_dir(path)
            .map_err(|source| ConfigError::Io {
                path: path.to_path_buf(),
                source,
            })?
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| {
                let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
                p.is_file() && !name.starts_with('.') && !name.ends_with('~')
            })
            .collect();
        entries.sort();
        for entry in entries {
            load_profile_defaults_into(&entry, vars)?;
        }
        return Ok(());
    }
    let raw = fs::read_to_string(path).map_err(|source| ConfigError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    parse_str_into(&raw, path.parent(), vars, true)
}

pub fn parse_str_into<S: BuildHasher>(
    raw: &str,
    base_dir: Option<&Path>,
    vars: &mut HashMap<String, String, S>,
    incremental_mode: bool,
) -> Result<(), ConfigError> {
    // Snapshot prior layer values of incremental variables so accumulation happens cleanly
    // at file/layer boundaries rather than duplicating multiple assignments within one file.
    let prior_incremental: Vec<(&str, String)> = if incremental_mode {
        INCREMENTAL_VARS
            .iter()
            .filter_map(|&k| {
                vars.get(k)
                    .filter(|v| !v.is_empty())
                    .map(|v| (k, v.clone()))
            })
            .collect()
    } else {
        Vec::new()
    };

    let joined = join_continuations(raw);
    let mut lines = joined.lines().peekable();
    let mut modified_in_file: Vec<String> = Vec::new();

    while let Some(line) = lines.next() {
        let trimmed = strip_comment_unquoted(line).trim();
        if trimmed.is_empty() {
            continue;
        }

        // Handle `source <file>` or `. <file>`
        if let Some(src_arg) = trimmed
            .strip_prefix("source ")
            .or_else(|| trimmed.strip_prefix(". "))
        {
            let expanded = expand_vars(unquote(src_arg.trim()), vars);
            let target = Path::new(&expanded);
            let resolved = if target.is_absolute() {
                target.to_path_buf()
            } else if let Some(dir) = base_dir {
                dir.join(target)
            } else {
                target.to_path_buf()
            };
            if resolved.is_file() {
                load_file_into(&resolved, vars)?;
            }
            continue;
        }

        let clean = trimmed.strip_prefix("export ").unwrap_or(trimmed).trim();
        let Some((key, raw_val)) = clean.split_once('=') else {
            continue;
        };
        let key = key.trim();
        if key.is_empty() || !key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
            continue;
        }

        // Handle multiline quoted values (e.g. `USE="foo\n bar\n" # comment`)
        let mut val_buf = raw_val.trim().to_owned();
        while has_unclosed_quote(&val_buf) {
            let Some(next_line) = lines.next() else {
                break;
            };
            val_buf.push(' ');
            val_buf.push_str(next_line.trim());
        }
        let val_clean = strip_comment_unquoted(&val_buf).trim();

        let val = eval_value(val_clean, vars);
        if incremental_mode && !modified_in_file.iter().any(|k| k == key) {
            modified_in_file.push(key.to_owned());
        }
        vars.insert(key.to_owned(), val);
    }

    if incremental_mode {
        for (key, prev) in prior_incremental {
            if !modified_in_file.iter().any(|k| k == key) {
                continue;
            }
            if let Some(cur) = vars.get(key) {
                if cur.is_empty() {
                    vars.insert(key.to_owned(), prev);
                } else if !cur.starts_with(&prev) {
                    vars.insert(key.to_owned(), format!("{prev} {cur}"));
                }
            }
        }
    }

    Ok(())
}

fn join_continuations(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' && matches!(chars.peek(), Some('\n' | '\r')) {
            if chars.next() == Some('\r') && chars.peek() == Some(&'\n') {
                chars.next();
            }
            continue;
        }
        out.push(c);
    }
    out
}

fn strip_comment_unquoted(line: &str) -> &str {
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if !in_single => escaped = true,
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            '#' if !in_single && !in_double => return &line[..idx],
            _ => {}
        }
    }
    line
}

fn has_unclosed_quote(s: &str) -> bool {
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    for ch in s.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if !in_single => escaped = true,
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            _ => {}
        }
    }
    in_single || in_double
}

fn unquote(s: &str) -> &str {
    if ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
        && s.len() >= 2
    {
        return &s[1..s.len() - 1];
    }
    s
}

fn eval_value<S: BuildHasher>(raw: &str, vars: &HashMap<String, String, S>) -> String {
    let s = raw.trim();
    if s.starts_with('\'') && s.ends_with('\'') && s.len() >= 2 {
        return s[1..s.len() - 1].to_owned();
    }
    let body = if s.starts_with('"') && s.ends_with('"') && s.len() >= 2 {
        &s[1..s.len() - 1]
    } else {
        s
    };
    expand_vars(body, vars)
}

fn expand_vars<S: BuildHasher>(input: &str, vars: &HashMap<String, String, S>) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            out.push(bytes[i + 1] as char);
            i += 2;
            continue;
        }
        if bytes[i] == b'$' && i + 1 < bytes.len() {
            if bytes[i + 1] == b'{' {
                if let Some(close) = input[i + 2..].find('}') {
                    let name = &input[i + 2..i + 2 + close];
                    if let Some(val) = vars.get(name) {
                        out.push_str(val);
                    }
                    i = i + 2 + close + 1;
                    continue;
                }
            } else if bytes[i + 1].is_ascii_alphabetic() || bytes[i + 1] == b'_' {
                let start = i + 1;
                let mut end = start;
                while end < bytes.len()
                    && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_')
                {
                    end += 1;
                }
                let name = &input[start..end];
                if let Some(val) = vars.get(name) {
                    out.push_str(val);
                }
                i = end;
                continue;
            }
        }
        // Copy UTF-8 character safely
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustc_hash::FxHashMap;

    #[test]
    fn shell_var_expansion_and_multiline() {
        let mut vars = FxHashMap::default();
        parse_str_into(
            r#"
            COMMON_FLAGS="-O2 -pipe"
            CFLAGS="${COMMON_FLAGS} -march=native"
            USE="systemd
                 wayland -X" # trailing comment
            "#,
            None,
            &mut vars,
            false,
        )
        .unwrap();
        assert_eq!(vars.get("CFLAGS").unwrap(), "-O2 -pipe -march=native");
        assert_eq!(vars.get("USE").unwrap(), "systemd wayland -X");
    }
}
