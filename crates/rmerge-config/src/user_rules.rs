use std::fs;
use std::path::Path;

use compact_str::CompactString;
use rmerge_pms::Atom;

use crate::ConfigError;
use crate::profile::collect_config_files;

/// Rule associating a package `Atom` with one or more string tokens (USE flags, keywords, env files).
#[derive(Debug, Clone)]
pub struct AtomRule {
    pub atom: Atom,
    pub values: Vec<CompactString>,
}

/// User overrides loaded from `/etc/portage/package.*`.
#[derive(Debug, Clone, Default)]
pub struct UserRules {
    pub package_use: Vec<AtomRule>,
    pub package_accept_keywords: Vec<AtomRule>,
    pub package_mask: Vec<Atom>,
    pub package_unmask: Vec<Atom>,
    pub package_license: Vec<AtomRule>,
    pub package_env: Vec<AtomRule>,
}

impl UserRules {
    pub fn load(etc_portage: &Path) -> Result<Self, ConfigError> {
        let mut rules = Self::default();

        let p_use = etc_portage.join("package.use");
        if p_use.exists() {
            parse_atom_values_file(&p_use, &mut rules.package_use)?;
        }

        let p_kw = etc_portage.join("package.accept_keywords");
        if p_kw.exists() {
            parse_atom_values_file(&p_kw, &mut rules.package_accept_keywords)?;
        }
        let p_kw_legacy = etc_portage.join("package.keywords");
        if p_kw_legacy.exists() {
            parse_atom_values_file(&p_kw_legacy, &mut rules.package_accept_keywords)?;
        }

        let p_mask = etc_portage.join("package.mask");
        if p_mask.exists() {
            parse_atom_list_file(&p_mask, &mut rules.package_mask, None)?;
        }

        let p_unmask = etc_portage.join("package.unmask");
        if p_unmask.exists() {
            parse_atom_list_file(&p_unmask, &mut rules.package_unmask, None)?;
        }

        let p_lic = etc_portage.join("package.license");
        if p_lic.exists() {
            parse_atom_values_file(&p_lic, &mut rules.package_license)?;
        }

        let p_env = etc_portage.join("package.env");
        if p_env.exists() {
            parse_atom_values_file(&p_env, &mut rules.package_env)?;
        }

        Ok(rules)
    }
}

pub(crate) fn parse_atom_values_file(
    path: &Path,
    out: &mut Vec<AtomRule>,
) -> Result<(), ConfigError> {
    for file in collect_config_files(path)? {
        let content =
            fs::read_to_string(&file).map_err(|source| ConfigError::Io { path: file, source })?;
        for line in content.lines() {
            let line = line.split('#').next().unwrap_or("").trim();
            if line.is_empty() {
                continue;
            }
            let mut parts = line.split_whitespace();
            let Some(atom_str) = parts.next() else {
                continue;
            };
            let Ok(atom) = atom_str.parse::<Atom>() else {
                continue;
            };
            let mut values = Vec::new();
            let mut expand_prefix: Option<String> = None;
            for tok in parts {
                if let Some(var) = tok.strip_suffix(':')
                    && !var.is_empty()
                {
                    expand_prefix = Some(var.to_ascii_lowercase());
                    continue;
                }
                if let Some(ref prefix) = expand_prefix {
                    if tok == "-*" {
                        values.push(CompactString::from(format!("-{prefix}_*")));
                    } else if let Some(neg) = tok.strip_prefix('-') {
                        values.push(CompactString::from(format!("-{prefix}_{neg}")));
                    } else {
                        values.push(CompactString::from(format!("{prefix}_{tok}")));
                    }
                } else {
                    values.push(CompactString::new(tok));
                }
            }
            out.push(AtomRule { atom, values });
        }
    }
    Ok(())
}

pub(crate) fn parse_atom_list_file(
    path: &Path,
    added: &mut Vec<Atom>,
    mut removed: Option<&mut Vec<Atom>>,
) -> Result<(), ConfigError> {
    for file in collect_config_files(path)? {
        let content =
            fs::read_to_string(&file).map_err(|source| ConfigError::Io { path: file, source })?;
        for line in content.lines() {
            let line = line.split('#').next().unwrap_or("").trim();
            if line.is_empty() {
                continue;
            }
            if let Some(neg) = line.strip_prefix('-') {
                if let Ok(atom) = neg.parse::<Atom>()
                    && let Some(ref mut rem) = removed
                {
                    rem.push(atom);
                }
            } else if let Ok(atom) = line.parse::<Atom>() {
                added.push(atom);
            }
        }
    }
    Ok(())
}
