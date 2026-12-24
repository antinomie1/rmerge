use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

use blake2::{Blake2b512, Digest};
use md5::Md5;
use rmerge_pms::{HashAlgo, ManifestEntry};
use sha2::{Sha256, Sha512};

use crate::RepoError;

/// Multi-algorithm digest result computed in a single streaming pass over a file.
#[derive(Debug, Clone)]
pub struct FileDigests {
    pub size: u64,
    pub md5: String,
    pub sha256: String,
    pub sha512: String,
    pub blake2b: String,
}

impl FileDigests {
    pub fn for_algo(&self, algo: HashAlgo) -> &str {
        match algo {
            HashAlgo::Md5 => &self.md5,
            HashAlgo::Sha256 => &self.sha256,
            HashAlgo::Sha512 => &self.sha512,
            HashAlgo::Blake2b => &self.blake2b,
        }
    }
}

/// Computes MD5, SHA256, SHA512, and BLAKE2B-512 in a single sequential streaming read.
pub fn compute_file_digests(path: &Path) -> Result<FileDigests, RepoError> {
    let mut file = File::open(path).map_err(|source| RepoError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let mut buf = vec![0u8; 64 * 1024];
    let mut md5 = Md5::new();
    let mut sha256 = Sha256::new();
    let mut sha512 = Sha512::new();
    let mut blake2b = Blake2b512::new();
    let mut size = 0u64;

    loop {
        let n = file.read(&mut buf).map_err(|source| RepoError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        if n == 0 {
            break;
        }
        let chunk = &buf[..n];
        size += n as u64;
        md5.update(chunk);
        sha256.update(chunk);
        sha512.update(chunk);
        blake2b.update(chunk);
    }

    Ok(FileDigests {
        size,
        md5: hex::encode(md5.finalize()),
        sha256: hex::encode(sha256.finalize()),
        sha512: hex::encode(sha512.finalize()),
        blake2b: hex::encode(blake2b.finalize()),
    })
}

/// Computes only MD5 hex digest (fast path for Portage `CONTENTS` records).
pub fn compute_file_md5(path: &Path) -> Result<String, io::Error> {
    let mut file = File::open(path)?;
    let mut buf = vec![0u8; 64 * 1024];
    let mut hasher = Md5::new();
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Computes BLAKE2B-512 and SHA512 digests for in-memory bytes (used for GPKG Manifest).
pub fn compute_bytes_digests(bytes: &[u8]) -> (String, String) {
    let b2 = hex::encode(Blake2b512::digest(bytes));
    let s512 = hex::encode(Sha512::digest(bytes));
    (b2, s512)
}

/// Verifies a file on disk against a parsed GLEP 74 `ManifestEntry`.
pub fn verify_manifest_entry(path: &Path, entry: &ManifestEntry) -> Result<FileDigests, RepoError> {
    let digests = compute_file_digests(path)?;
    if digests.size != entry.size {
        return Err(RepoError::SizeMismatch {
            file: entry.path.clone(),
            expected: entry.size,
            actual: digests.size,
        });
    }
    for (algo, expected) in &entry.hashes {
        let actual = digests.for_algo(*algo);
        if !actual.eq_ignore_ascii_case(expected) {
            return Err(RepoError::ChecksumMismatch {
                file: entry.path.clone(),
                expected: expected.clone(),
                actual: actual.to_owned(),
            });
        }
    }
    Ok(digests)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::NamedTempFile;

    #[test]
    fn single_pass_digests() {
        let mut tmp = NamedTempFile::new().unwrap();
        tmp.write_all(b"hello gentoo").unwrap();
        let d = compute_file_digests(tmp.path()).unwrap();
        assert_eq!(d.size, 12);
        assert_eq!(d.md5.len(), 32);
        assert_eq!(d.sha256.len(), 64);
        assert_eq!(d.sha512.len(), 128);
        assert_eq!(d.blake2b.len(), 128);
    }
}
