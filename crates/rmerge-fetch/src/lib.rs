#![doc = "Multi-threaded segmented distfile downloader, Manifest verifier, and parallel repository sync."]

pub mod download;
pub mod sync;

use std::io;
use std::path::PathBuf;

use rmerge_pms::{Manifest, SrcUriEntry};
use thiserror::Error;

pub use download::{
    DownloadOptions, expand_distfile_urls, fetch_distfiles, fetch_url_to_file, glep75_prefix,
};
pub use sync::{SyncOptions, SyncReport, sync_repositories};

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
    pub manifest: Option<rmerge_pms::ManifestEntry>,
}

/// Builds `DistfileTask` entries from parsed `SRC_URI` filenames and a package's `Manifest`.
pub fn build_distfile_tasks(
    entries: &[&SrcUriEntry],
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
