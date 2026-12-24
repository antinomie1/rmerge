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

/// Binary repository configuration from `/etc/portage/binrepos.conf`.
#[derive(Debug, Clone)]
pub struct BinRepoConfig {
    pub name: CompactString,
    pub sync_uri: String,
    pub location: Option<PathBuf>,
    pub priority: i32,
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
) -> Result<IndexMap<CompactString, BinRepoConfig>, ConfigError> {
    let mut raw: IndexMap<String, Vec<(String, String)>> = IndexMap::new();
    let dir = paths.etc_portage().join("binrepos.conf");
    if dir.exists() {
        load_ini_path(&dir, &mut raw)?;
    }

    let mut out = IndexMap::new();
    for (section, pairs) in raw {
        if section == "DEFAULT" {
            continue;
        }
        let mut sync_uri = None;
        let mut location = None;
        let mut priority = 0;
        for (k, v) in pairs {
            match k.as_str() {
                "sync-uri" => sync_uri = Some(v),
                "location" => location = Some(PathBuf::from(v)),
                "priority" => {
                    if let Ok(p) = v.parse::<i32>() {
                        priority = p;
                    }
                }
                _ => {}
            }
        }
        if let Some(uri) = sync_uri {
            let name = CompactString::new(&section);
            out.insert(
                name.clone(),
                BinRepoConfig {
                    name,
                    sync_uri: uri,
                    location,
                    priority,
                },
            );
        }
    }
    out.sort_by(|_, a, _, b| b.priority.cmp(&a.priority));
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
