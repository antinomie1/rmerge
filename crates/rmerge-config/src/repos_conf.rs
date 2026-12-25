use std::fs;
use std::path::{Path, PathBuf};

use compact_str::CompactString;
use indexmap::IndexMap;

use crate::{ConfigError, PortagePaths};

/// Single ebuild repository configuration from `/etc/portage/repos.conf`.
#[derive(Debug, Clone)]
pub struct RepoConfig {
    pub name: CompactString,
    pub location: PathBuf,
    pub sync_type: Option<CompactString>,
    pub sync_uri: Option<String>,
    pub sync_depth: Option<u32>,
    pub priority: i32,
    pub auto_sync: bool,
    pub masters: Vec<CompactString>,
}

/// Collection of configured ebuild repositories.
#[derive(Debug, Clone, Default)]
pub struct ReposConfig {
    pub main_repo: CompactString,
    pub repos: IndexMap<CompactString, RepoConfig>,
}

/// Returns true if `url` points at an official Gentoo / upstream host rather than a third-party mirror.
pub fn is_official_gentoo_host(url: &str) -> bool {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .or_else(|| url.strip_prefix("rsync://"))
        .or_else(|| url.strip_prefix("ftp://"))
        .unwrap_or(url);
    let host = rest
        .split('/')
        .next()
        .unwrap_or("")
        .split(':')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    host == "gentoo.org"
        || host.ends_with(".gentoo.org")
        || host == "gentoozh.org"
        || host.ends_with(".gentoozh.org")
}

/// Stable-sorts URIs so third-party/regional mirrors always take precedence over official hosts
/// while preserving the user's configured order within each tier.
pub fn prioritize_mirrors<S: AsRef<str>>(urls: &[S]) -> Vec<String> {
    let mut mirrors = Vec::with_capacity(urls.len());
    let mut official = Vec::new();
    for u in urls {
        let s = u.as_ref().trim();
        if s.is_empty() {
            continue;
        }
        if is_official_gentoo_host(s) {
            if !official.iter().any(|x| x == s) {
                official.push(s.to_owned());
            }
        } else if !mirrors.iter().any(|x| x == s) {
            mirrors.push(s.to_owned());
        }
    }
    mirrors.extend(official);
    mirrors
}

/// Binary repository configuration from `/etc/portage/binrepos.conf` or `PORTAGE_BINHOST`.
#[derive(Debug, Clone)]
pub struct BinRepoConfig {
    pub name: CompactString,
    /// Ordered candidate sync URIs (third-party mirrors prioritized ahead of official URIs).
    pub sync_uris: Vec<String>,
    pub location: Option<PathBuf>,
    pub priority: i32,
    pub verify_signature: bool,
    pub fetchcommand: Option<String>,
}

impl BinRepoConfig {
    /// Primary (highest-priority mirror) sync URI for this binrepo.
    pub fn primary_uri(&self) -> &str {
        self.sync_uris.first().map_or("", String::as_str)
    }

    /// True if the primary sync URI is a third-party/regional mirror rather than official Gentoo.
    pub fn is_mirror(&self) -> bool {
        self.sync_uris
            .first()
            .is_some_and(|u| !is_official_gentoo_host(u))
    }

    /// Returns ordered candidate base URIs for this binrepo: configured `sync_uris` first
    /// (already mirror-prioritized), plus automatic Gentoo mirror fallbacks (derived from
    /// `GENTOO_MIRRORS`) when this binrepo serves a standard `/releases/.../binpackages/...` tree.
    pub fn candidate_uris_with_mirrors(&self, gentoo_mirrors: &[String]) -> Vec<String> {
        let mut out = self.sync_uris.clone();
        let releases_suffix = self.sync_uris.iter().find_map(|u| {
            let idx = u.find("/releases/")?;
            let suffix = &u[idx..];
            suffix.contains("/binpackages/").then_some(suffix)
        });
        if let Some(suffix) = releases_suffix {
            let mut fallbacks = Vec::new();
            for m in gentoo_mirrors {
                let base = m.trim_end_matches('/');
                // Skip overlay-only mirrors (e.g. gentoo-zh) that don't mirror Gentoo `/releases/`.
                if base.contains("gentoo-zh") || base.contains("gentoozh") {
                    continue;
                }
                let candidate = format!("{base}{suffix}");
                if !out
                    .iter()
                    .any(|u| u.trim_end_matches('/') == candidate.trim_end_matches('/'))
                {
                    fallbacks.push(candidate);
                }
            }
            for fb in prioritize_mirrors(&fallbacks) {
                if !out
                    .iter()
                    .any(|u| u.trim_end_matches('/') == fb.trim_end_matches('/'))
                {
                    out.push(fb);
                }
            }
        }
        out
    }
}

impl ReposConfig {
    pub fn load(paths: &PortagePaths) -> Result<Self, ConfigError> {
        let mut main_repo = CompactString::const_new("gentoo");
        let mut raw_sections: IndexMap<String, Vec<(String, String)>> = IndexMap::new();

        // System defaults first, then user `/etc/portage/repos.conf`.
        let system_default = paths
            .config_root
            .join("usr/share/portage/config/repos.conf");
        if system_default.exists() {
            load_ini_path(&system_default, &mut raw_sections)?;
        }

        let user_repos = paths.etc_portage().join("repos.conf");
        if user_repos.exists() {
            load_ini_path(&user_repos, &mut raw_sections)?;
        }

        if let Some(defaults) = raw_sections.get("DEFAULT") {
            for (k, v) in defaults {
                if k == "main-repo" && !v.is_empty() {
                    main_repo = CompactString::new(v);
                }
            }
        }

        let mut repos = IndexMap::new();
        for (section, pairs) in raw_sections {
            if section == "DEFAULT" {
                continue;
            }
            let mut location: Option<PathBuf> = None;
            let mut sync_type = None;
            let mut sync_uri = None;
            let mut sync_depth = None;
            let mut priority = if section == main_repo.as_str() {
                -1000
            } else {
                0
            };
            let mut auto_sync = true;
            let mut masters = Vec::new();

            for (k, v) in pairs {
                match k.as_str() {
                    "location" => location = Some(PathBuf::from(v)),
                    "sync-type" => sync_type = Some(CompactString::new(v)),
                    "sync-uri" => sync_uri = Some(v),
                    "sync-depth" => sync_depth = v.parse::<u32>().ok(),
                    "priority" => {
                        if let Ok(p) = v.parse::<i32>() {
                            priority = p;
                        }
                    }
                    "auto-sync" => auto_sync = !matches!(v.as_str(), "no" | "false" | "0"),
                    "masters" => {
                        masters = v.split_whitespace().map(CompactString::new).collect();
                    }
                    _ => {}
                }
            }

            if let Some(loc) = location {
                let name = CompactString::new(&section);
                repos.insert(
                    name.clone(),
                    RepoConfig {
                        name,
                        location: loc,
                        sync_type,
                        sync_uri,
                        sync_depth,
                        priority,
                        auto_sync,
                        masters,
                    },
                );
            }
        }

        // Fallback default gentoo repo if repos.conf is absent.
        if repos.is_empty() {
            let fallback = paths.root.join("var/db/repos/gentoo");
            if fallback.is_dir() {
                repos.insert(
                    CompactString::const_new("gentoo"),
                    RepoConfig {
                        name: CompactString::const_new("gentoo"),
                        location: fallback,
                        sync_type: Some(CompactString::const_new("rsync")),
                        sync_uri: Some("rsync://rsync.gentoo.org/gentoo-portage".to_owned()),
                        sync_depth: None,
                        priority: -1000,
                        auto_sync: true,
                        masters: Vec::new(),
                    },
                );
            }
        }

        // Sort repositories by descending priority (higher priority overlays win).
        repos.sort_by(|_, a, _, b| b.priority.cmp(&a.priority));

        Ok(Self { main_repo, repos })
    }

    pub fn get(&self, name: &str) -> Option<&RepoConfig> {
        self.repos.get(name)
    }

    pub fn main(&self) -> Option<&RepoConfig> {
        self.repos
            .get(self.main_repo.as_str())
            .or_else(|| self.repos.values().next())
    }
}

pub fn load_binrepos(
    paths: &PortagePaths,
    portage_binhost: Option<&str>,
) -> Result<IndexMap<CompactString, BinRepoConfig>, ConfigError> {
    let mut raw: IndexMap<String, Vec<(String, String)>> = IndexMap::new();

    // Load system default `/usr/share/portage/config/binrepos.conf` first (e.g. `[DEFAULT] verify-signature`).
    let sys_default = paths
        .config_root
        .join("usr/share/portage/config/binrepos.conf");
    if sys_default.exists() {
        load_ini_path(&sys_default, &mut raw)?;
    }

    let dir = paths.etc_portage().join("binrepos.conf");
    if dir.exists() {
        load_ini_path(&dir, &mut raw)?;
    }

    let mut default_verify_sig = false;
    let mut default_fetchcommand: Option<String> = None;
    if let Some(defaults) = raw.get("DEFAULT") {
        for (k, v) in defaults {
            match k.as_str() {
                "verify-signature" => {
                    default_verify_sig =
                        matches!(v.to_ascii_lowercase().as_str(), "true" | "yes" | "1");
                }
                "fetchcommand" if !v.is_empty() => default_fetchcommand = Some(v.clone()),
                _ => {}
            }
        }
    }

    let mut out = IndexMap::new();
    for (section, pairs) in raw {
        if section == "DEFAULT" {
            continue;
        }
        let mut raw_uris: Vec<String> = Vec::new();
        let mut location = None;
        let mut priority = 0;
        let mut verify_signature = default_verify_sig;
        let mut fetchcommand = default_fetchcommand.clone();
        for (k, v) in pairs {
            match k.as_str() {
                "sync-uri" => {
                    raw_uris = v.split_whitespace().map(ToOwned::to_owned).collect();
                }
                "location" if !v.is_empty() => location = Some(PathBuf::from(v)),
                "priority" => {
                    if let Ok(p) = v.parse::<i32>() {
                        priority = p;
                    }
                }
                "verify-signature" => {
                    verify_signature =
                        matches!(v.to_ascii_lowercase().as_str(), "true" | "yes" | "1");
                }
                "fetchcommand" if !v.is_empty() => fetchcommand = Some(v),
                _ => {}
            }
        }
        let sync_uris = prioritize_mirrors(&raw_uris);
        if !sync_uris.is_empty() {
            let name = CompactString::new(&section);
            out.insert(
                name.clone(),
                BinRepoConfig {
                    name,
                    sync_uris,
                    location,
                    priority,
                    verify_signature,
                    fetchcommand,
                },
            );
        }
    }

    // Legacy `PORTAGE_BINHOST` from `make.conf` or environment (space-separated URIs).
    if let Some(binhost_str) = portage_binhost {
        let raw_list: Vec<&str> = binhost_str.split_whitespace().collect();
        let prioritized = prioritize_mirrors(&raw_list);
        for (idx, uri) in prioritized.into_iter().enumerate() {
            let already = out.values().any(|r| {
                r.sync_uris
                    .iter()
                    .any(|u| u.trim_end_matches('/') == uri.trim_end_matches('/'))
            });
            if already {
                continue;
            }
            let name = CompactString::from(format!("portage-binhost-{}", idx + 1));
            out.insert(
                name.clone(),
                BinRepoConfig {
                    name,
                    sync_uris: vec![uri],
                    location: None,
                    // Legacy PORTAGE_BINHOST sits below explicit positive-priority binrepos
                    // while still preferring mirrors over official hosts.
                    priority: -i32::try_from(idx).unwrap_or(1000) - 1,
                    verify_signature: default_verify_sig,
                    fetchcommand: default_fetchcommand.clone(),
                },
            );
        }
    }

    // Sort by: (1) descending explicit priority, (2) third-party mirror before official Gentoo host.
    out.sort_by(|_, a, _, b| {
        b.priority
            .cmp(&a.priority)
            .then_with(|| b.is_mirror().cmp(&a.is_mirror()))
    });
    Ok(out)
}

fn load_ini_path(
    path: &Path,
    sections: &mut IndexMap<String, Vec<(String, String)>>,
) -> Result<(), ConfigError> {
    if path.is_file() {
        parse_ini_file(path, sections)?;
    } else if path.is_dir() {
        let mut entries: Vec<PathBuf> = fs::read_dir(path)
            .map_err(|source| ConfigError::Io {
                path: path.to_path_buf(),
                source,
            })?
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| {
                let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
                !name.starts_with('.') && !name.ends_with('~')
            })
            .collect();
        entries.sort();
        for entry in entries {
            if entry.is_file() {
                parse_ini_file(&entry, sections)?;
            }
        }
    }
    Ok(())
}

fn parse_ini_file(
    path: &Path,
    sections: &mut IndexMap<String, Vec<(String, String)>>,
) -> Result<(), ConfigError> {
    let content = fs::read_to_string(path).map_err(|source| ConfigError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let mut current = String::from("DEFAULT");

    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') {
            continue;
        }
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            trimmed[1..trimmed.len() - 1]
                .trim()
                .clone_into(&mut current);
            sections.entry(current.clone()).or_default();
            continue;
        }
        if let Some((k, v)) = trimmed.split_once('=') {
            sections
                .entry(current.clone())
                .or_default()
                .push((k.trim().to_owned(), v.trim().to_owned()));
        }
    }
    Ok(())
}
