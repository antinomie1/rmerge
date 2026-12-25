use std::fs;
use std::path::{Path, PathBuf};

use compact_str::CompactString;
use rmerge_pms::{Atom, Cpv, Eapi};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::shell_vars;
use crate::user_rules::{AtomRule, parse_atom_list_file, parse_atom_values_file};
use crate::{ConfigError, PortagePaths, ReposConfig};

/// Flattened profile hierarchy resolved from `/etc/portage/make.profile`
/// and optional `/etc/portage/profile` user overrides.
#[derive(Debug, Clone, Default)]
pub struct ProfileStack {
    pub directories: Vec<PathBuf>,
    pub vars: FxHashMap<String, String>,
    pub system_packages: Vec<Atom>,
    pub package_mask: Vec<Atom>,
    pub package_use: Vec<AtomRule>,
    pub use_mask: FxHashSet<CompactString>,
    pub use_force: FxHashSet<CompactString>,
    pub package_use_mask: Vec<AtomRule>,
    pub package_use_force: Vec<AtomRule>,
    pub use_stable_mask: FxHashSet<CompactString>,
    pub use_stable_force: FxHashSet<CompactString>,
    pub package_use_stable_mask: Vec<AtomRule>,
    pub package_use_stable_force: Vec<AtomRule>,
    pub use_stable: FxHashSet<CompactString>,
    pub package_use_stable: Vec<AtomRule>,
    /// Legacy PMS Section 5.2.6 `package.provided` entries (EAPI < 7).
    pub package_provided: Vec<Cpv>,
}

impl ProfileStack {
    pub fn load(paths: &PortagePaths, repos: &ReposConfig) -> Result<Self, ConfigError> {
        let mut stack = Self::default();
        let mut visited = FxHashSet::default();

        let make_profile = paths.etc_portage().join("make.profile");
        if make_profile.exists() {
            let canonical = fs::canonicalize(&make_profile).unwrap_or(make_profile);
            collect_profile_dirs(&canonical, repos, &mut visited, &mut stack.directories)?;
        }

        // User local profile override directory (`/etc/portage/profile`) comes last.
        let user_profile = paths.etc_portage().join("profile");
        if user_profile.is_dir() {
            let canonical = fs::canonicalize(&user_profile).unwrap_or(user_profile);
            collect_profile_dirs(&canonical, repos, &mut visited, &mut stack.directories)?;
        }

        // Apply each directory in inheritance order (parents before children).
        let dirs = stack.directories.clone();
        for dir in &dirs {
            let _eapi = read_profile_eapi(dir);

            let make_defaults = dir.join("make.defaults");
            if make_defaults.is_file() {
                shell_vars::load_profile_defaults_into(&make_defaults, &mut stack.vars)?;
            }

            let packages = dir.join("packages");
            if packages.is_file() {
                apply_packages_file(&packages, &mut stack.system_packages)?;
            }

            let pkg_mask = dir.join("package.mask");
            if pkg_mask.exists() {
                apply_atom_mask_path(&pkg_mask, &mut stack.package_mask)?;
            }

            let pkg_use = dir.join("package.use");
            if pkg_use.exists() {
                parse_atom_values_file(&pkg_use, &mut stack.package_use)?;
            }

            let use_mask = dir.join("use.mask");
            if use_mask.exists() {
                apply_flag_set_path(&use_mask, &mut stack.use_mask)?;
            }

            let use_force = dir.join("use.force");
            if use_force.exists() {
                apply_flag_set_path(&use_force, &mut stack.use_force)?;
            }

            let pkg_use_mask = dir.join("package.use.mask");
            if pkg_use_mask.exists() {
                parse_atom_values_file(&pkg_use_mask, &mut stack.package_use_mask)?;
            }

            let pkg_use_force = dir.join("package.use.force");
            if pkg_use_force.exists() {
                parse_atom_values_file(&pkg_use_force, &mut stack.package_use_force)?;
            }

            let use_stable_mask = dir.join("use.stable.mask");
            if use_stable_mask.exists() {
                apply_flag_set_path(&use_stable_mask, &mut stack.use_stable_mask)?;
            }

            let use_stable_force = dir.join("use.stable.force");
            if use_stable_force.exists() {
                apply_flag_set_path(&use_stable_force, &mut stack.use_stable_force)?;
            }

            let pkg_use_stable_mask = dir.join("package.use.stable.mask");
            if pkg_use_stable_mask.exists() {
                parse_atom_values_file(&pkg_use_stable_mask, &mut stack.package_use_stable_mask)?;
            }

            let pkg_use_stable_force = dir.join("package.use.stable.force");
            if pkg_use_stable_force.exists() {
                parse_atom_values_file(&pkg_use_stable_force, &mut stack.package_use_stable_force)?;
            }

            let use_stable = dir.join("use.stable");
            if use_stable.exists() {
                apply_flag_set_path(&use_stable, &mut stack.use_stable)?;
            }

            let pkg_use_stable = dir.join("package.use.stable");
            if pkg_use_stable.exists() {
                parse_atom_values_file(&pkg_use_stable, &mut stack.package_use_stable)?;
            }

            let pkg_provided = dir.join("package.provided");
            if pkg_provided.exists() {
                apply_package_provided_path(&pkg_provided, &mut stack.package_provided)?;
            }
        }

        Ok(stack)
    }
}

fn collect_profile_dirs(
    dir: &Path,
    repos: &ReposConfig,
    visited: &mut FxHashSet<PathBuf>,
    out: &mut Vec<PathBuf>,
) -> Result<(), ConfigError> {
    if !dir.is_dir() || !visited.insert(dir.to_path_buf()) {
        return Ok(());
    }

    let parent_file = dir.join("parent");
    if parent_file.is_file() {
        let content = fs::read_to_string(&parent_file).map_err(|source| ConfigError::Io {
            path: parent_file.clone(),
            source,
        })?;
        for line in content.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let parent_path = if let Some((repo_name, rel)) = line.split_once(':') {
                let target_repo = if repo_name.is_empty() {
                    repos.main()
                } else {
                    repos.get(repo_name)
                };
                match target_repo {
                    Some(r) => r.location.join("profiles").join(rel),
                    None => continue,
                }
            } else {
                dir.join(line)
            };
            let canonical = fs::canonicalize(&parent_path).unwrap_or(parent_path);
            collect_profile_dirs(&canonical, repos, visited, out)?;
        }
    }

    out.push(dir.to_path_buf());
    Ok(())
}

fn read_profile_eapi(dir: &Path) -> Eapi {
    let eapi_file = dir.join("eapi");
    if let Ok(raw) = fs::read_to_string(&eapi_file)
        && let Ok(e) = raw.trim().parse::<Eapi>()
    {
        return e;
    }
    // EAPI 9 rule: check top-level `profiles/eapi` if present.
    let mut cur = dir.parent();
    while let Some(p) = cur {
        if p.file_name().and_then(|n| n.to_str()) == Some("profiles") {
            if let Ok(raw) = fs::read_to_string(p.join("eapi"))
                && let Ok(e) = raw.trim().parse::<Eapi>()
            {
                return e;
            }
            break;
        }
        cur = p.parent();
    }
    Eapi::Eapi0
}

fn apply_packages_file(path: &Path, system: &mut Vec<Atom>) -> Result<(), ConfigError> {
    let content = fs::read_to_string(path).map_err(|source| ConfigError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    for line in content.lines() {
        let line = line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if let Some(neg) = line.strip_prefix("-*") {
            if let Ok(atom) = neg.parse::<Atom>() {
                system.retain(|a| a != &atom);
            }
        } else if let Some(sys) = line.strip_prefix('*')
            && let Ok(atom) = sys.parse::<Atom>()
        {
            system.push(atom);
        }
    }
    Ok(())
}

fn apply_atom_mask_path(path: &Path, masks: &mut Vec<Atom>) -> Result<(), ConfigError> {
    let mut added = Vec::new();
    let mut removed = Vec::new();
    parse_atom_list_file(path, &mut added, Some(&mut removed))?;
    if !removed.is_empty() {
        masks.retain(|a| !removed.contains(a));
    }
    masks.extend(added);
    Ok(())
}

fn apply_package_provided_path(path: &Path, provided: &mut Vec<Cpv>) -> Result<(), ConfigError> {
    let files = collect_config_files(path)?;
    for file in files {
        let content =
            fs::read_to_string(&file).map_err(|source| ConfigError::Io { path: file, source })?;
        for line in content.lines() {
            let line = line.split('#').next().unwrap_or("").trim();
            if line.is_empty() {
                continue;
            }
            if let Some(neg) = line.strip_prefix('-') {
                if let Ok(cpv) = neg.parse::<Cpv>() {
                    provided.retain(|p| p != &cpv);
                }
            } else if let Ok(cpv) = line.parse::<Cpv>()
                && !provided.contains(&cpv)
            {
                provided.push(cpv);
            }
        }
    }
    Ok(())
}

fn apply_flag_set_path(
    path: &Path,
    flags: &mut FxHashSet<CompactString>,
) -> Result<(), ConfigError> {
    let files = collect_config_files(path)?;
    for file in files {
        let content =
            fs::read_to_string(&file).map_err(|source| ConfigError::Io { path: file, source })?;
        for line in content.lines() {
            let line = line.split('#').next().unwrap_or("").trim();
            if line.is_empty() {
                continue;
            }
            if let Some(neg) = line.strip_prefix('-') {
                flags.remove(neg);
            } else {
                flags.insert(CompactString::new(line));
            }
        }
    }
    Ok(())
}

pub(crate) fn collect_config_files(path: &Path) -> Result<Vec<PathBuf>, ConfigError> {
    if path.is_file() {
        return Ok(vec![path.to_path_buf()]);
    }
    if !path.is_dir() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    walk_sorted(path, &mut out)?;
    Ok(out)
}

fn walk_sorted(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), ConfigError> {
    let mut entries: Vec<PathBuf> = fs::read_dir(dir)
        .map_err(|source| ConfigError::Io {
            path: dir.to_path_buf(),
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
        if entry.is_dir() {
            walk_sorted(&entry, out)?;
        } else if entry.is_file() {
            out.push(entry);
        }
    }
    Ok(())
}
