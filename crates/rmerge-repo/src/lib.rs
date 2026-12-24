#![doc = "Unified repository index, VDB, GPKG/XPAK binpkg, crypto verification, and file locks."]

pub mod binpkg;
pub mod crypto;
pub mod index;
pub mod lock;
pub mod vdb;

use std::path::PathBuf;
use thiserror::Error;

pub use binpkg::{
    BinHostIndex, BinPkgFormat, BinPkgHeader, BinPkgIndexEntry, GpkgBuilder, SignatureStatus,
    read_binpkg_metadata, update_local_packages_index, verify_gpkg_signature,
};
pub use crypto::{FileDigests, compute_file_digests, verify_manifest_entry};
pub use index::{EbuildRecord, RepoIndex};
pub use lock::FileLock;
pub use vdb::{ContentEntry, InstalledPkg, PreservedLib, Vdb, WorldFile};

#[derive(Debug, Error)]
pub enum RepoError {
    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("PMS parse error: {0}")]
    Pms(#[from] rmerge_pms::PmsError),
    #[error("cache serialization error: {0}")]
    Cache(String),
    #[error("checksum mismatch for {file}: expected {expected}, got {actual}")]
    ChecksumMismatch {
        file: String,
        expected: String,
        actual: String,
    },
    #[error("size mismatch for {file}: expected {expected} bytes, got {actual} bytes")]
    SizeMismatch {
        file: String,
        expected: u64,
        actual: u64,
    },
    #[error("invalid binary package {path}: {msg}")]
    InvalidBinPkg { path: PathBuf, msg: String },
    #[error("lock error on {path}: {msg}")]
    Lock { path: PathBuf, msg: String },
}
