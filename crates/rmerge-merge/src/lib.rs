#![doc = "Atomic filesystem merger, `CONFIG_PROTECT`, ELF dependency scanner, and Portage VDB writer."]

pub mod elf;
pub mod protect;
pub mod vdb_write;

use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use rayon::prelude::*;
use rmerge_config::{EffectiveUse, PortageConfig};
use rmerge_pms::Cpv;
use rmerge_repo::crypto::compute_file_md5;
use rmerge_repo::{ContentEntry, EbuildRecord, FileLock, InstalledPkg, Vdb};
use rustc_hash::FxHashSet;
use thiserror::Error;

pub use elf::{ElfScanReport, scan_image_elfs};
pub use protect::resolve_protected_path;

#[derive(Debug, Error)]
pub enum MergeError {
    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("file collision detected on {path} (owned by {owner})")]
    Collision { path: PathBuf, owner: String },
    #[error("repo/lock error: {0}")]
    Repo(#[from] rmerge_repo::RepoError),
}

/// Summary of an atomic merge operation.
#[derive(Debug, Clone)]
pub struct MergeReport {
    pub cpv: Cpv,
    pub installed_files: usize,
    pub total_bytes: u64,
    pub protected_configs: Vec<PathBuf>,
    pub preserved_libs: Vec<PathBuf>,
    pub counter: u64,
}

/// Summary of an unmerge operation.
#[derive(Debug, Clone)]
pub struct UnmergeReport {
    pub cpv: Cpv,
    pub removed_files: usize,
    pub preserved_libs: Vec<PathBuf>,
}

/// Atomically merges staged image `${D}` into `${ROOT}`, writes a Portage-compatible VDB entry,
/// and cleans up obsolete files from `replacing` (if upgrading/reinstalling).
#[allow(clippy::too_many_arguments)]
pub fn merge_image(
    image_dir: &Path,
    record: &EbuildRecord,
    ebuild_source: Option<&Path>,
    eff_use: &EffectiveUse,
    env_bz2: &[u8],
    replacing: Option<&InstalledPkg>,
    config: &PortageConfig,
    vdb: &Vdb,
) -> Result<MergeReport, MergeError> {
    let lock_path = config.paths.vdb_dir().join(".rmerge_vdb.lock");
    let _lock = FileLock::lock_exclusive(&lock_path)?;

    let root = &config.paths.root;
    let mut staged = walk_staged_image(image_dir)?;

    // Honor `INSTALL_MASK` and `FEATURES="nodoc noman noinfo"` from `make.conf`.
    if !config.install_mask.is_empty() {
        staged
            .dirs
            .retain(|rel| !config.is_install_masked(&PathBuf::from("/").join(rel)));
        staged
            .files
            .retain(|rel| !config.is_install_masked(&PathBuf::from("/").join(rel)));
        staged
            .symlinks
            .retain(|(rel, _, _)| !config.is_install_masked(&PathBuf::from("/").join(rel)));
    }

    // 1. Parallel MD5 computation + ELF scan across all staged regular files.
    let file_hashes: Vec<(PathBuf, String, u64, i64)> = staged
        .files
        .par_iter()
        .filter_map(|rel| {
            let src = image_dir.join(rel);
            let meta = fs::symlink_metadata(&src).ok()?;
            let md5 = compute_file_md5(&src).ok()?;
            Some((rel.clone(), md5, meta.len(), meta.mtime()))
        })
        .collect();

    let elf_report = scan_image_elfs(image_dir, &staged.files);

    // 2. Collision protection check against VDB owners (and unowned files under `collision-protect`),
    //    honoring `COLLISION_IGNORE` from `make.conf` / `make.globals`.
    let strict_collision = config.has_feature("collision-protect");
    let protect_owned = config.has_feature("protect-owned");
    if strict_collision || protect_owned {
        let owners = vdb.build_file_owners();
        for (rel, _, _, _) in &file_hashes {
            let abs = PathBuf::from("/").join(rel);
            if config.is_collision_ignored(&abs) {
                continue;
            }
            if let Some(existing_owners) = owners.get(&abs) {
                let conflict = existing_owners.iter().find(|owner| {
                    **owner != record.cpv && replacing.is_none_or(|r| r.cpv != **owner)
                });
                if let Some(other) = conflict {
                    return Err(MergeError::Collision {
                        path: abs,
                        owner: other.to_string(),
                    });
                }
            } else if strict_collision {
                let live = root.join(rel);
                if fs::symlink_metadata(&live).is_ok() {
                    return Err(MergeError::Collision {
                        path: abs,
                        owner: "unowned file".to_owned(),
                    });
                }
            }
        }
    }

    // 3. Create directories in `${ROOT}` first.
    let mut contents =
        Vec::with_capacity(staged.dirs.len() + file_hashes.len() + staged.symlinks.len());
    for rel in &staged.dirs {
        let dst = root.join(rel);
        fs::create_dir_all(&dst).map_err(|source| MergeError::Io {
            path: dst.clone(),
            source,
        })?;
        contents.push(ContentEntry::Dir {
            path: PathBuf::from("/").join(rel),
        });
    }

    // 4. Atomically install regular files with CONFIG_PROTECT handling.
    let mut protected_configs = Vec::new();
    let mut total_bytes = 0u64;
    let mut new_paths: FxHashSet<PathBuf> = FxHashSet::default();

    for (rel, md5, size, mtime) in &file_hashes {
        let src = image_dir.join(rel);
        let abs_logical = PathBuf::from("/").join(rel);
        new_paths.insert(abs_logical.clone());
        total_bytes += *size;

        let live_dst = root.join(rel);
        let (final_dst, was_protected) = if config.is_config_protected(&abs_logical) {
            resolve_protected_path(&live_dst, md5)
        } else {
            (live_dst.clone(), false)
        };

        if was_protected {
            protected_configs.push(final_dst.clone());
        }

        atomic_install_file(&src, &final_dst)?;
        contents.push(ContentEntry::Obj {
            path: abs_logical,
            md5: md5.clone(),
            mtime: *mtime,
        });
    }

    // 5. Atomically install symlinks.
    for (rel, target, mtime) in &staged.symlinks {
        let abs_logical = PathBuf::from("/").join(rel);
        new_paths.insert(abs_logical.clone());
        let live_dst = root.join(rel);
        atomic_install_symlink(target, &live_dst)?;
        contents.push(ContentEntry::Sym {
            path: abs_logical,
            target: target.clone(),
            mtime: *mtime,
        });
    }

    // 6. Commit atomic Portage VDB directory (`-MERGING-<pf>` -> `<pf>`).
    let counter = vdb.next_counter();
    let build_time = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());

    vdb_write::write_vdb_atomic(
        &config.paths.vdb_dir(),
        record,
        ebuild_source,
        eff_use,
        config,
        vdb,
        &contents,
        &elf_report,
        env_bz2,
        counter,
        total_bytes,
        build_time,
    )?;

    // 7. Remove obsolete files from the replaced package version (honoring `preserve-libs` & `UNINSTALL_IGNORE`).
    let mut preserved_libs = Vec::new();
    if let Some(old) = replacing
        && old.cpv != record.cpv
    {
        preserved_libs = cleanup_replaced_files(old, &new_paths, root, config, vdb);
        let _ = fs::remove_dir_all(&old.vdb_dir);
    }

    // 8. Refresh dynamic linker cache (`ldconfig`) whenever shared libraries are installed.
    refresh_ldconfig_if_needed(root, &contents);

    Ok(MergeReport {
        cpv: record.cpv.clone(),
        installed_files: file_hashes.len() + staged.symlinks.len(),
        total_bytes,
        protected_configs,
        preserved_libs,
        counter,
    })
}

/// Unmerges an installed package from `${ROOT}` and deletes its VDB record.
pub fn unmerge_package(
    pkg: &InstalledPkg,
    config: &PortageConfig,
    vdb: &Vdb,
) -> Result<UnmergeReport, MergeError> {
    let lock_path = config.paths.vdb_dir().join(".rmerge_vdb.lock");
    let _lock = FileLock::lock_exclusive(&lock_path)?;

    let root = &config.paths.root;
    let contents = pkg.read_contents()?;

    let keep_libs = config.has_feature("preserve-libs");
    let preserved = if keep_libs {
        collect_needed_sonames(vdb, &pkg.cpv)
    } else {
        FxHashSet::default()
    };
    let mut preserved_libs = Vec::new();
    let mut removed_files = 0usize;
    let mut dirs = Vec::new();

    for entry in &contents {
        match entry {
            ContentEntry::Dir { path } => dirs.push(path.clone()),
            ContentEntry::Obj { path, .. } | ContentEntry::Sym { path, .. } => {
                if config.is_uninstall_ignored(path) {
                    continue;
                }
                if keep_libs && is_preserved_soname(path, &preserved) {
                    preserved_libs.push(path.clone());
                    continue;
                }
                let live = root.join(path.strip_prefix("/").unwrap_or(path));
                if fs::symlink_metadata(&live).is_ok() {
                    let _ = fs::remove_file(&live);
                    removed_files += 1;
                }
            }
        }
    }

    // Remove empty directories deepest-first.
    dirs.sort_by_key(|d| std::cmp::Reverse(d.as_os_str().len()));
    for dir in dirs {
        let live = root.join(dir.strip_prefix("/").unwrap_or(&dir));
        let _ = fs::remove_dir(&live);
    }

    if pkg.vdb_dir.exists() {
        fs::remove_dir_all(&pkg.vdb_dir).map_err(|source| MergeError::Io {
            path: pkg.vdb_dir.clone(),
            source,
        })?;
    }

    refresh_ldconfig_if_needed(root, &contents);

    Ok(UnmergeReport {
        cpv: pkg.cpv.clone(),
        removed_files,
        preserved_libs,
    })
}

/// Refreshes `/etc/ld.so.cache` via `/sbin/ldconfig` when shared libraries or `ld.so.conf`
/// entries are merged or removed (matching Portage's post-merge `ldconfig` behavior).
fn refresh_ldconfig_if_needed(root: &Path, contents: &[ContentEntry]) {
    let touches_shlib = contents.iter().any(|entry| {
        let p = match entry {
            ContentEntry::Obj { path, .. } | ContentEntry::Sym { path, .. } => path,
            ContentEntry::Dir { .. } => return false,
        };
        let s = p.to_string_lossy();
        s.ends_with(".so") || s.contains(".so.") || s.starts_with("/etc/ld.so.conf")
    });
    if !touches_shlib {
        return;
    }
    let ldconfig = [Path::new("/sbin/ldconfig"), Path::new("/usr/sbin/ldconfig")]
        .into_iter()
        .find(|p| p.is_file());
    let Some(bin) = ldconfig else {
        return;
    };
    let mut cmd = std::process::Command::new(bin);
    if root != Path::new("/") {
        cmd.arg("-r").arg(root);
    }
    let _ = cmd
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

fn cleanup_replaced_files(
    old: &InstalledPkg,
    new_paths: &FxHashSet<PathBuf>,
    root: &Path,
    config: &PortageConfig,
    vdb: &Vdb,
) -> Vec<PathBuf> {
    let Ok(old_contents) = old.read_contents() else {
        return Vec::new();
    };
    let preserve_libs = config.has_feature("preserve-libs");
    let needed = if preserve_libs {
        collect_needed_sonames(vdb, &old.cpv)
    } else {
        FxHashSet::default()
    };
    let mut preserved = Vec::new();
    let mut old_dirs = Vec::new();

    for entry in old_contents {
        match entry {
            ContentEntry::Dir { path } => old_dirs.push(path),
            ContentEntry::Obj { path, .. } | ContentEntry::Sym { path, .. } => {
                if new_paths.contains(&path) || config.is_uninstall_ignored(&path) {
                    continue;
                }
                if preserve_libs && is_preserved_soname(&path, &needed) {
                    preserved.push(path);
                    continue;
                }
                let live = root.join(path.strip_prefix("/").unwrap_or(&path));
                let _ = fs::remove_file(&live);
            }
        }
    }

    old_dirs.sort_by_key(|d| std::cmp::Reverse(d.as_os_str().len()));
    for dir in old_dirs {
        let live = root.join(dir.strip_prefix("/").unwrap_or(&dir));
        let _ = fs::remove_dir(&live);
    }
    preserved
}

fn collect_needed_sonames(vdb: &Vdb, excluding: &Cpv) -> FxHashSet<String> {
    let mut needed = FxHashSet::default();
    for pkg in &vdb.packages {
        if pkg.cpv == *excluding {
            continue;
        }
        for line in &pkg.needed_elf2 {
            // Format: `arch;path;soname;rpath;needed1,needed2;multilib`
            let mut cols = line.split(';');
            if let Some(deps) = cols.nth(4) {
                for dep in deps.split(',').filter(|d| !d.is_empty()) {
                    needed.insert(dep.to_owned());
                }
            }
        }
    }
    needed
}

fn is_preserved_soname(path: &Path, needed: &FxHashSet<String>) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    name.contains(".so") && needed.contains(name)
}

fn atomic_install_file(src: &Path, dst: &Path) -> Result<(), MergeError> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent).map_err(|source| MergeError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    }
    let tmp_name = format!(
        ".rmerge_tmp_{}_{}",
        std::process::id(),
        dst.file_name().and_then(|n| n.to_str()).unwrap_or("file")
    );
    let tmp_dst = dst.with_file_name(tmp_name);

    fs::copy(src, &tmp_dst).map_err(|source| MergeError::Io {
        path: tmp_dst.clone(),
        source,
    })?;
    if let Ok(meta) = fs::metadata(src) {
        let _ = fs::set_permissions(&tmp_dst, fs::Permissions::from_mode(meta.mode()));
    }
    fs::rename(&tmp_dst, dst).map_err(|source| MergeError::Io {
        path: dst.to_path_buf(),
        source,
    })?;
    Ok(())
}

fn atomic_install_symlink(target: &Path, dst: &Path) -> Result<(), MergeError> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent).map_err(|source| MergeError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    }
    let tmp_name = format!(
        ".rmerge_sym_{}_{}",
        std::process::id(),
        dst.file_name().and_then(|n| n.to_str()).unwrap_or("link")
    );
    let tmp_dst = dst.with_file_name(tmp_name);
    let _ = fs::remove_file(&tmp_dst);
    symlink(target, &tmp_dst).map_err(|source| MergeError::Io {
        path: tmp_dst.clone(),
        source,
    })?;
    fs::rename(&tmp_dst, dst).map_err(|source| MergeError::Io {
        path: dst.to_path_buf(),
        source,
    })?;
    Ok(())
}

struct StagedTree {
    dirs: Vec<PathBuf>,
    files: Vec<PathBuf>,
    symlinks: Vec<(PathBuf, PathBuf, i64)>,
}

fn walk_staged_image(root: &Path) -> Result<StagedTree, MergeError> {
    let mut tree = StagedTree {
        dirs: Vec::new(),
        files: Vec::new(),
        symlinks: Vec::new(),
    };
    walk_recursive(root, root, &mut tree)?;
    tree.dirs.sort();
    tree.files.sort();
    tree.symlinks.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(tree)
}

fn walk_recursive(root: &Path, dir: &Path, out: &mut StagedTree) -> Result<(), MergeError> {
    let entries = fs::read_dir(dir).map_err(|source| MergeError::Io {
        path: dir.to_path_buf(),
        source,
    })?;
    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        let rel = path.strip_prefix(root).unwrap_or(&path).to_path_buf();
        let meta = fs::symlink_metadata(&path).map_err(|source| MergeError::Io {
            path: path.clone(),
            source,
        })?;
        let ft = meta.file_type();
        if ft.is_symlink() {
            let target = fs::read_link(&path).map_err(|source| MergeError::Io {
                path: path.clone(),
                source,
            })?;
            out.symlinks.push((rel, target, meta.mtime()));
        } else if ft.is_dir() {
            out.dirs.push(rel);
            walk_recursive(root, &path, out)?;
        } else if ft.is_file() {
            out.files.push(rel);
        }
    }
    Ok(())
}
