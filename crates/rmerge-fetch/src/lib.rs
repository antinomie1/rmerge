#![doc = "Lightweight parallel distfile downloader with Manifest verification and repo sync."]

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

use rayon::prelude::*;
use rmerge_config::{PortageConfig, RepoConfig};
use rmerge_pms::{Manifest, ManifestEntry};
use rmerge_repo::{FileLock, verify_manifest_entry};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum FetchError {
    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("download failed for {filename}: {reason}")]
    DownloadFailed { filename: String, reason: String },
    #[error("verification failed: {0}")]
    Verify(#[from] rmerge_repo::RepoError),
    #[error("sync failed for repository '{repo}': {reason}")]
    SyncFailed { repo: String, reason: String },
}

/// Single distfile download request paired with its candidate URLs and optional Manifest entry.
#[derive(Debug, Clone)]
pub struct DistfileTask {
    pub filename: String,
    pub urls: Vec<String>,
    pub manifest: Option<ManifestEntry>,
}

/// Downloads and verifies a batch of distfiles in parallel into `${DISTDIR}` with mirror fallback.
pub fn fetch_distfiles(
    tasks: &[DistfileTask],
    config: &PortageConfig,
) -> Result<Vec<PathBuf>, FetchError> {
    fs::create_dir_all(&config.distdir).map_err(|source| FetchError::Io {
        path: config.distdir.clone(),
        source,
    })?;

    let mirrors = config.gentoo_mirrors();
    tasks
        .par_iter()
        .map(|task| fetch_one(task, &config.distdir, &mirrors))
        .collect()
}

fn fetch_one(task: &DistfileTask, distdir: &Path, mirrors: &[&str]) -> Result<PathBuf, FetchError> {
    let dest = distdir.join(&task.filename);
    let lock_path = distdir
        .join(".locks")
        .join(format!("{}.lock", task.filename));
    let _lock = FileLock::lock_exclusive(&lock_path)?;

    // Already present and valid?
    if dest.is_file() {
        if let Some(entry) = &task.manifest {
            if verify_manifest_entry(&dest, entry).is_ok() {
                return Ok(dest);
            }
        } else {
            return Ok(dest);
        }
    }

    // Build ordered candidate URL list: GENTOO_MIRRORS first, then upstream SRC_URI URLs.
    let mut candidates = Vec::with_capacity(mirrors.len() + task.urls.len());
    for mirror in mirrors {
        let base = mirror.trim_end_matches('/');
        candidates.push(format!("{base}/distfiles/{}", task.filename));
    }
    for url in &task.urls {
        if !url.starts_with("mirror://") {
            candidates.push(url.clone());
        }
    }

    let part_path = distdir.join(format!("{}.__rmerge_part__", task.filename));
    let mut last_err = String::from("no candidate URLs");

    for url in &candidates {
        match download_with_resume(url, &part_path) {
            Ok(()) => {
                if let Some(entry) = &task.manifest {
                    match verify_manifest_entry(&part_path, entry) {
                        Ok(_) => {
                            fs::rename(&part_path, &dest).map_err(|source| FetchError::Io {
                                path: dest.clone(),
                                source,
                            })?;
                            return Ok(dest);
                        }
                        Err(e) => {
                            let _ = fs::remove_file(&part_path);
                            last_err = e.to_string();
                        }
                    }
                } else {
                    fs::rename(&part_path, &dest).map_err(|source| FetchError::Io {
                        path: dest.clone(),
                        source,
                    })?;
                    return Ok(dest);
                }
            }
            Err(e) => {
                last_err = e;
            }
        }
    }

    Err(FetchError::DownloadFailed {
        filename: task.filename.clone(),
        reason: last_err,
    })
}

fn download_with_resume(url: &str, part_path: &Path) -> Result<(), String> {
    let existing_len = fs::metadata(part_path).map_or(0, |m| m.len());
    let mut req = ureq::get(url);
    if existing_len > 0 {
        req = req.header("Range", &format!("bytes={existing_len}-"));
    }

    let resp = req.call().map_err(|e| e.to_string())?;
    let status = resp.status();
    let append = status == 206 && existing_len > 0;

    let mut file: File = if append {
        OpenOptions::new()
            .append(true)
            .open(part_path)
            .map_err(|e| e.to_string())?
    } else {
        File::create(part_path).map_err(|e| e.to_string())?
    };

    let mut reader = resp.into_body().into_reader();
    io::copy(&mut reader, &mut file).map_err(|e| e.to_string())?;
    file.flush().map_err(|e| e.to_string())?;
    Ok(())
}

/// Synchronizes all `auto-sync = yes` repositories (or a single named repo) using `git` or `rsync`.
pub fn sync_repositories(
    config: &PortageConfig,
    only_repo: Option<&str>,
) -> Result<Vec<String>, FetchError> {
    let mut synced = Vec::new();
    for repo in config.repos.repos.values() {
        if let Some(target) = only_repo {
            if repo.name != target {
                continue;
            }
        } else if !repo.auto_sync {
            continue;
        }
        sync_one_repo(repo)?;
        synced.push(repo.name.to_string());
    }
    Ok(synced)
}

fn sync_one_repo(repo: &RepoConfig) -> Result<(), FetchError> {
    let Some(sync_type) = repo.sync_type.as_deref() else {
        return Ok(());
    };
    let Some(uri) = repo.sync_uri.as_deref() else {
        return Ok(());
    };

    match sync_type {
        "git" => {
            let status = if repo.location.join(".git").exists() {
                Command::new("git")
                    .args(["-C", &repo.location.to_string_lossy(), "pull", "--ff-only"])
                    .status()
            } else {
                if let Some(parent) = repo.location.parent() {
                    let _ = fs::create_dir_all(parent);
                }
                Command::new("git")
                    .args([
                        "clone",
                        "--depth",
                        "1",
                        uri,
                        &repo.location.to_string_lossy(),
                    ])
                    .status()
            };
            let st = status.map_err(|e| FetchError::SyncFailed {
                repo: repo.name.to_string(),
                reason: e.to_string(),
            })?;
            if !st.success() {
                return Err(FetchError::SyncFailed {
                    repo: repo.name.to_string(),
                    reason: format!("git exited with {:?}", st.code()),
                });
            }
        }
        "rsync" => {
            fs::create_dir_all(&repo.location).map_err(|source| FetchError::Io {
                path: repo.location.clone(),
                source,
            })?;
            let src = if uri.ends_with('/') {
                uri.to_owned()
            } else {
                format!("{uri}/")
            };
            let st = Command::new("rsync")
                .args([
                    "-rlptDvz",
                    "--delete",
                    "--exclude=/distfiles",
                    "--exclude=/local",
                    "--exclude=/packages",
                    &src,
                    &repo.location.to_string_lossy(),
                ])
                .status()
                .map_err(|e| FetchError::SyncFailed {
                    repo: repo.name.to_string(),
                    reason: e.to_string(),
                })?;
            if !st.success() {
                return Err(FetchError::SyncFailed {
                    repo: repo.name.to_string(),
                    reason: format!("rsync exited with {:?}", st.code()),
                });
            }
        }
        other => {
            return Err(FetchError::SyncFailed {
                repo: repo.name.to_string(),
                reason: format!("unsupported sync-type: {other}"),
            });
        }
    }
    Ok(())
}

/// Builds `DistfileTask` entries from parsed `SRC_URI` filenames and a package's `Manifest`.
pub fn build_distfile_tasks(
    entries: &[&rmerge_pms::SrcUriEntry],
    manifest: Option<&Manifest>,
) -> Vec<DistfileTask> {
    let mut tasks: Vec<DistfileTask> = Vec::new();
    for entry in entries {
        if let Some(existing) = tasks
            .iter_mut()
            .find(|t| t.filename == entry.filename.as_str())
        {
            existing.urls.push(entry.url.clone());
        } else {
            let m = manifest.and_then(|m| m.find_dist(&entry.filename).cloned());
            tasks.push(DistfileTask {
                filename: entry.filename.to_string(),
                urls: vec![entry.url.clone()],
                manifest: m,
            });
        }
    }
    tasks
}
