use std::fmt::Write as FmtWrite;
use std::fs::{self, File};
use std::io::{self, Cursor, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use bzip2::read::BzDecoder;
use compact_str::CompactString;
use flate2::read::GzDecoder;
use lzma_rust2::XzReader;
use rmerge_config::{EffectiveUse, PortageConfig};
use rmerge_pms::{Cpv, Slot};
use rustc_hash::{FxHashMap, FxHashSet};
use tar::{Archive, Builder, Header};

use crate::RepoError;
use crate::crypto::{compute_bytes_digests, compute_file_digests};
use crate::index::EbuildRecord;

/// Supported Gentoo binary package container formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinPkgFormat {
    /// GLEP 78 GPKG (`.gpkg.tar`).
    Gpkg,
    /// Legacy XPAK (`.tbz2` / `.xpak`).
    Xpak,
}

/// Metadata extracted from a GPKG or XPAK binary package.
#[derive(Debug, Clone)]
pub struct BinPkgHeader {
    pub format: BinPkgFormat,
    pub metadata: FxHashMap<String, Vec<u8>>,
}

impl BinPkgHeader {
    pub fn get_str(&self, key: &str) -> Option<String> {
        self.metadata
            .get(key)
            .and_then(|b| std::str::from_utf8(b).ok())
            .map(|s| s.trim().to_owned())
    }
}

/// Outcome of `OpenPGP` signature verification on a GLEP 78 GPKG package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SignatureStatus {
    /// All present GPKG payload signatures verified cleanly against trusted keys.
    Verified,
    /// Package archive contains no detached `.sig` files.
    Unsigned,
    /// Local GPG keyring is unreadable or `gpg` binary is unavailable.
    KeyringUnavailable(String),
    /// Signature verification failed (tampered archive or untrusted key).
    Invalid(String),
}

/// Entry from a Gentoo binary repository `${PKGDIR}/Packages` index.
#[derive(Debug, Clone)]
pub struct BinPkgIndexEntry {
    pub binrepo: CompactString,
    pub cpv: Cpv,
    pub slot: Slot,
    pub repo: Option<CompactString>,
    pub build_id: Option<u64>,
    pub build_time: u64,
    pub size: u64,
    pub path: Option<String>,
    pub uri: Option<String>,
    pub local_file: Option<PathBuf>,
    pub is_local: bool,
    pub use_flags: FxHashSet<CompactString>,
    pub iuse: Vec<CompactString>,
    pub rdepend: String,
    pub md5: Option<String>,
    pub sha1: Option<String>,
    pub sha512: Option<String>,
    pub blake2b: Option<String>,
}

/// Aggregated index of locally cached binhost & `${PKGDIR}` `Packages` manifests.
#[derive(Debug, Default)]
pub struct BinHostIndex {
    by_cpv: FxHashMap<Cpv, Vec<BinPkgIndexEntry>>,
}

impl BinHostIndex {
    /// Loads cached binhost & local `${PKGDIR}` `Packages` entries matching `filter_cpvs`
    /// (if non-empty).
    pub fn load_for_cpvs(config: &PortageConfig, filter_cpvs: &FxHashSet<String>) -> Self {
        Self::load_for_cpvs_with_mode(config, filter_cpvs, true)
    }

    /// Loads matching binary package entries from `${PKGDIR}` and configured binrepos.
    /// When `include_remote` is false (`--usepkg` / `--usepkgonly`), only packages already
    /// available locally on disk (`${PKGDIR}` or `binrepo.location`) are included.
    pub fn load_for_cpvs_with_mode(
        config: &PortageConfig,
        filter_cpvs: &FxHashSet<String>,
        include_remote: bool,
    ) -> Self {
        let mut by_cpv: FxHashMap<Cpv, Vec<BinPkgIndexEntry>> = FxHashMap::default();
        let edb_binhost = config.paths.root.join("var/cache/edb/binhost");

        let ingest = |by_cpv: &mut FxHashMap<Cpv, Vec<BinPkgIndexEntry>>,
                      raw: &str,
                      repo_name: &str,
                      base_dir: Option<&Path>,
                      is_pkgdir: bool| {
            for mut entry in parse_packages_index_filtered(raw, repo_name, filter_cpvs) {
                let rel_path = entry.default_rel_path();
                let local_candidate = base_dir
                    .map(|d| d.join(&rel_path))
                    .filter(|p| p.is_file())
                    .or_else(|| {
                        let p = config.pkgdir.join(&rel_path);
                        p.is_file().then_some(p)
                    });
                entry.is_local = is_pkgdir || local_candidate.is_some();
                entry.local_file = local_candidate;
                if include_remote || entry.is_local {
                    by_cpv.entry(entry.cpv.clone()).or_default().push(entry);
                }
            }
        };

        let local_pkg_idx = config.pkgdir.join("Packages");
        if let Ok(raw) = fs::read_to_string(&local_pkg_idx) {
            ingest(&mut by_cpv, &raw, "local", Some(&config.pkgdir), true);
        }

        // Also discover loose `.gpkg.tar` files in `${PKGDIR}/<cat>/<pkg>/` not yet indexed in `Packages`.
        if config.pkgdir.is_dir() && !filter_cpvs.is_empty() {
            for cpv_str in filter_cpvs {
                let Ok(cpv) = cpv_str.parse::<Cpv>() else {
                    continue;
                };
                if by_cpv
                    .get(&cpv)
                    .is_some_and(|list| list.iter().any(|e| e.binrepo == "local"))
                {
                    continue;
                }
                let pkg_dir = config
                    .pkgdir
                    .join(cpv.category.as_str())
                    .join(cpv.package.as_str());
                if let Ok(rd) = fs::read_dir(&pkg_dir) {
                    let prefix = cpv.pf();
                    for item in rd.filter_map(Result::ok) {
                        let path = item.path();
                        let fname = item.file_name().to_string_lossy().into_owned();
                        if !fname.ends_with(".gpkg.tar") || !fname.starts_with(&prefix) {
                            continue;
                        }
                        if let Ok(hdr) = read_binpkg_metadata(&path) {
                            let slot = hdr
                                .get_str("SLOT")
                                .and_then(|s| s.parse().ok())
                                .unwrap_or_default();
                            let use_flags = hdr
                                .get_str("USE")
                                .map(|s| s.split_whitespace().map(CompactString::new).collect())
                                .unwrap_or_default();
                            let iuse = hdr
                                .get_str("IUSE")
                                .map(|s| s.split_whitespace().map(CompactString::new).collect())
                                .unwrap_or_default();
                            let build_id = hdr.get_str("BUILD_ID").and_then(|s| s.parse().ok());
                            let build_time = hdr
                                .get_str("BUILD_TIME")
                                .and_then(|s| s.parse().ok())
                                .unwrap_or(0);
                            let size = fs::metadata(&path).map_or(0, |m| m.len());
                            by_cpv
                                .entry(cpv.clone())
                                .or_default()
                                .push(BinPkgIndexEntry {
                                    binrepo: CompactString::const_new("local"),
                                    cpv: cpv.clone(),
                                    slot,
                                    repo: hdr.get_str("repository").map(CompactString::new),
                                    build_id,
                                    build_time,
                                    size,
                                    path: Some(format!("{}/{}/{fname}", cpv.category, cpv.package)),
                                    uri: None,
                                    local_file: Some(path),
                                    is_local: true,
                                    use_flags,
                                    iuse,
                                    rdepend: hdr.get_str("RDEPEND").unwrap_or_default(),
                                    md5: None,
                                    sha1: None,
                                    sha512: None,
                                    blake2b: None,
                                });
                        }
                    }
                }
            }
        }

        let gentoo_mirrors = config.gentoo_mirrors();
        for repo in config.binrepos.values() {
            let mut candidates = Vec::new();
            if let Some(loc) = &repo.location {
                candidates.push(loc.join("Packages"));
            }
            for uri in repo.candidate_uris_with_mirrors(&gentoo_mirrors) {
                if let Some(stripped) = uri
                    .strip_prefix("https://")
                    .or_else(|| uri.strip_prefix("http://"))
                {
                    let rel = stripped.trim_end_matches('/');
                    candidates.push(edb_binhost.join(rel).join("Packages"));
                }
            }

            for path in candidates {
                if let Ok(raw) = fs::read_to_string(&path) {
                    ingest(
                        &mut by_cpv,
                        &raw,
                        repo.name.as_str(),
                        repo.location.as_deref(),
                        false,
                    );
                    break;
                }
            }
        }

        Self { by_cpv }
    }

    /// Loads all entries from configured binhosts.
    pub fn load(config: &PortageConfig) -> Self {
        Self::load_for_cpvs(config, &FxHashSet::default())
    }

    /// Finds the highest-priority, newest (`BUILD_ID` / `BUILD_TIME`) binary package matching
    /// `cpv` and exact effective USE flags (`--binpkg-respect-use=y` semantics).
    pub fn find_matching(
        &self,
        cpv: &Cpv,
        eff_use: &FxHashSet<CompactString>,
        iuse: &[CompactString],
    ) -> Option<&BinPkgIndexEntry> {
        self.find_all_matching(cpv, eff_use, iuse)
            .into_iter()
            .next()
    }

    /// Returns all matching binary packages ordered by binrepo priority, then newest `BUILD_ID` / `BUILD_TIME`.
    pub fn find_all_matching(
        &self,
        cpv: &Cpv,
        eff_use: &FxHashSet<CompactString>,
        iuse: &[CompactString],
    ) -> Vec<&BinPkgIndexEntry> {
        self.find_all_matching_opts(cpv, None, eff_use, iuse, true, false)
    }

    /// Full Portage-compatible binary package matcher supporting `SLOT` checks,
    /// `--binpkg-respect-use=y|n`, and `--usepkg` (`local_only`) filtering.
    pub fn find_all_matching_opts(
        &self,
        cpv: &Cpv,
        slot: Option<&Slot>,
        eff_use: &FxHashSet<CompactString>,
        iuse: &[CompactString],
        respect_use: bool,
        local_only: bool,
    ) -> Vec<&BinPkgIndexEntry> {
        let Some(entries) = self.by_cpv.get(cpv) else {
            return Vec::new();
        };
        let declared: FxHashSet<&str> = iuse
            .iter()
            .map(|f| f.trim_start_matches(['+', '-']))
            .collect();

        // Preserve binrepo priority ordering while picking highest BUILD_ID / BUILD_TIME within each binrepo.
        let mut by_repo: Vec<(CompactString, Vec<&BinPkgIndexEntry>)> = Vec::new();
        for entry in entries {
            if local_only && !entry.is_local {
                continue;
            }
            if let Some(s) = slot
                && entry.slot.slot != s.slot
            {
                continue;
            }
            if respect_use {
                let matches_use = declared
                    .iter()
                    .all(|&flag| eff_use.contains(flag) == entry.use_flags.contains(flag));
                if !matches_use {
                    continue;
                }
            }
            if let Some((_, list)) = by_repo.iter_mut().find(|(r, _)| *r == entry.binrepo) {
                list.push(entry);
            } else {
                by_repo.push((entry.binrepo.clone(), vec![entry]));
            }
        }

        let mut out = Vec::new();
        for (_, mut list) in by_repo {
            list.sort_by(|a, b| {
                b.build_id
                    .unwrap_or(0)
                    .cmp(&a.build_id.unwrap_or(0))
                    .then_with(|| b.build_time.cmp(&a.build_time))
            });
            out.extend(list);
        }
        out
    }
}

impl BinPkgIndexEntry {
    /// Returns the relative archive path under `${PKGDIR}` or binhost base URI.
    pub fn default_rel_path(&self) -> String {
        if let Some(p) = &self.path {
            return p.clone();
        }
        match self.build_id {
            Some(id) => format!(
                "{}/{}/{}-{id}.gpkg.tar",
                self.cpv.category,
                self.cpv.package,
                self.cpv.pf()
            ),
            None => format!(
                "{}/{}/{}.gpkg.tar",
                self.cpv.category,
                self.cpv.package,
                self.cpv.pf()
            ),
        }
    }
}

/// Parses a Portage `${PKGDIR}/Packages` index file.
pub fn parse_packages_index(raw: &str, binrepo: &str) -> Vec<BinPkgIndexEntry> {
    parse_packages_index_filtered(raw, binrepo, &FxHashSet::default())
}

fn parse_packages_index_filtered(
    raw: &str,
    binrepo: &str,
    filter_cpvs: &FxHashSet<String>,
) -> Vec<BinPkgIndexEntry> {
    let mut entries = Vec::new();
    let mut sections = raw.split("\n\n");
    let header_uri = sections.next().and_then(|hdr| {
        hdr.lines()
            .find_map(|l| l.strip_prefix("URI:").map(|v| v.trim().to_owned()))
    });

    // Sections are separated by blank lines; the first section is the global header.
    for block in sections {
        if !filter_cpvs.is_empty() {
            let Some(cpv_val) = block
                .lines()
                .find_map(|l| l.strip_prefix("CPV:").map(str::trim))
            else {
                continue;
            };
            if !filter_cpvs.contains(cpv_val) {
                continue;
            }
        }
        let mut fields: FxHashMap<&str, &str> = FxHashMap::default();
        for line in block.lines() {
            if let Some((k, v)) = line.split_once(':') {
                fields.insert(k.trim(), v.trim());
            }
        }
        let Some(cpv_str) = fields.get("CPV") else {
            continue;
        };
        let Ok(cpv) = cpv_str.parse::<Cpv>() else {
            continue;
        };
        let slot = fields
            .get("SLOT")
            .and_then(|s| s.parse().ok())
            .unwrap_or_default();
        let build_id = fields.get("BUILD_ID").and_then(|s| s.parse().ok());
        let build_time = fields
            .get("BUILD_TIME")
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        let size = fields.get("SIZE").and_then(|s| s.parse().ok()).unwrap_or(0);
        let use_flags = fields
            .get("USE")
            .map(|s| s.split_whitespace().map(CompactString::new).collect())
            .unwrap_or_default();
        let iuse = fields
            .get("IUSE")
            .map(|s| s.split_whitespace().map(CompactString::new).collect())
            .unwrap_or_default();

        entries.push(BinPkgIndexEntry {
            binrepo: CompactString::new(binrepo),
            cpv,
            slot,
            repo: fields.get("REPO").map(|&s| CompactString::new(s)),
            build_id,
            build_time,
            size,
            path: fields.get("PATH").map(|&s| s.to_owned()),
            uri: fields
                .get("URI")
                .map(|&s| s.to_owned())
                .or_else(|| header_uri.clone()),
            local_file: None,
            is_local: false,
            use_flags,
            iuse,
            rdepend: fields.get("RDEPEND").copied().unwrap_or("").to_owned(),
            md5: fields.get("MD5").map(|&s| s.to_owned()),
            sha1: fields.get("SHA1").map(|&s| s.to_owned()),
            sha512: fields.get("SHA512").map(|&s| s.to_owned()),
            blake2b: fields.get("BLAKE2B").map(|&s| s.to_owned()),
        });
    }
    entries
}

/// Updates or creates `${PKGDIR}/Packages` atomically after building a local GPKG binary package,
/// keeping local binary packages immediately discoverable by `rmerge -k` and `emerge -k`.
pub fn update_local_packages_index(
    pkgdir: &Path,
    record: &EbuildRecord,
    gpkg_path: &Path,
    eff_use: &EffectiveUse,
    build_id: Option<u64>,
) -> Result<(), RepoError> {
    let digests = compute_file_digests(gpkg_path)?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let rel_path = gpkg_path
        .strip_prefix(pkgdir)
        .unwrap_or(gpkg_path)
        .to_string_lossy()
        .into_owned();
    let cpv_str = record.cpv.to_string();

    let mut use_sorted: Vec<&str> = eff_use.enabled.iter().map(CompactString::as_str).collect();
    use_sorted.sort_unstable();
    let iuse_joined: String = record
        .meta
        .iuse
        .iter()
        .map(CompactString::as_str)
        .collect::<Vec<_>>()
        .join(" ");

    let mut new_block = String::new();
    if let Some(id) = build_id {
        let _ = writeln!(new_block, "BUILD_ID: {id}");
    }
    let _ = writeln!(
        new_block,
        "BUILD_TIME: {now}\nCPV: {cpv_str}\nEAPI: {}\nIUSE: {iuse_joined}\nMD5: {}\nPATH: {rel_path}\nREPO: {}\nSHA512: {}\nBLAKE2B: {}\nSIZE: {}\nSLOT: {}\nUSE: {}",
        record.meta.eapi,
        digests.md5,
        record.repo,
        digests.sha512,
        digests.blake2b,
        digests.size,
        record.meta.slot,
        use_sorted.join(" "),
    );
    if !record.meta.rdepend.is_empty() {
        let _ = writeln!(new_block, "RDEPEND: {}", record.meta.rdepend);
    }

    let idx_path = pkgdir.join("Packages");
    let mut kept_blocks: Vec<String> = Vec::new();
    if let Ok(existing) = fs::read_to_string(&idx_path) {
        for block in existing.split("\n\n").skip(1) {
            let trimmed = block.trim();
            if trimmed.is_empty() {
                continue;
            }
            let same_cpv = trimmed
                .lines()
                .find_map(|l| l.strip_prefix("CPV:").map(str::trim))
                == Some(cpv_str.as_str());
            let same_bid = trimmed.lines().find_map(|l| {
                l.strip_prefix("BUILD_ID:")
                    .and_then(|v| v.trim().parse().ok())
            }) == build_id;
            if same_cpv && same_bid {
                continue;
            }
            kept_blocks.push(format!("{trimmed}\n"));
        }
    }
    kept_blocks.push(new_block);

    let mut content = format!(
        "PACKAGES: {}\nTIMESTAMP: {now}\nVERSION: 0\n\n",
        kept_blocks.len()
    );
    content.push_str(&kept_blocks.join("\n"));

    let tmp_path = pkgdir.join(".Packages.rmerge_tmp");
    fs::write(&tmp_path, content).map_err(|source| RepoError::Io {
        path: tmp_path.clone(),
        source,
    })?;
    fs::rename(&tmp_path, &idx_path).map_err(|source| RepoError::Io {
        path: idx_path,
        source,
    })?;
    Ok(())
}

/// Verifies detached `OpenPGP` signatures (`metadata.tar.*.sig`, `image.tar.*.sig`) embedded
/// inside a GLEP 78 `.gpkg.tar` package using host `/usr/bin/gpg` across process boundaries.
pub fn verify_gpkg_signature(gpkg_path: &Path, gnupg_dir: &Path) -> SignatureStatus {
    let Ok(file) = File::open(gpkg_path) else {
        return SignatureStatus::Invalid(format!("cannot open {}", gpkg_path.display()));
    };
    let Ok(tmp) = tempfile::tempdir() else {
        return SignatureStatus::KeyringUnavailable("cannot create temp dir".to_owned());
    };

    let mut archive = Archive::new(file);
    let Ok(entries) = archive.entries() else {
        return SignatureStatus::Invalid("invalid tar archive".to_owned());
    };

    let mut extracted: Vec<PathBuf> = Vec::new();
    for entry in entries.flatten() {
        let Ok(rel) = entry.path().map(std::borrow::Cow::into_owned) else {
            continue;
        };
        let Some(fname) = rel.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let interesting = fname.starts_with("metadata.tar")
            || fname.starts_with("image.tar")
            || fname.starts_with("Manifest");
        if !interesting {
            continue;
        }
        let dest = tmp.path().join(fname);
        let mut entry = entry;
        if let Ok(mut out) = File::create(&dest)
            && io::copy(&mut entry, &mut out).is_ok()
        {
            extracted.push(dest);
        }
    }

    let sig_pairs: Vec<(PathBuf, PathBuf)> = extracted
        .iter()
        .filter_map(|sig| {
            let name = sig.file_name()?.to_str()?;
            let payload_name = name.strip_suffix(".sig")?;
            let payload = tmp.path().join(payload_name);
            payload.is_file().then_some((sig.clone(), payload))
        })
        .collect();

    if sig_pairs.is_empty() {
        return SignatureStatus::Unsigned;
    }

    // Determine usable GNUPGHOME: prefer configured `/etc/portage/gnupg`, falling back to
    // importing `/usr/share/openpgp-keys/gentoo-release.asc` into an ephemeral keyring when unprivileged.
    let mut ephemeral_gpg: Option<tempfile::TempDir> = None;
    let effective_gnupg = if gnupg_dir.is_dir() && fs::read_dir(gnupg_dir).is_ok() {
        gnupg_dir.to_path_buf()
    } else {
        let release_key = Path::new("/usr/share/openpgp-keys/gentoo-release.asc");
        if release_key.is_file()
            && let Ok(ephem) = tempfile::tempdir()
        {
            let import_ok = Command::new("gpg")
                .env("GNUPGHOME", ephem.path())
                .args(["--batch", "--quiet", "--import"])
                .arg(release_key)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success());
            if import_ok {
                let p = ephem.path().to_path_buf();
                ephemeral_gpg = Some(ephem);
                p
            } else {
                return SignatureStatus::KeyringUnavailable(format!(
                    "keyring {} unreadable and fallback key import failed",
                    gnupg_dir.display()
                ));
            }
        } else {
            return SignatureStatus::KeyringUnavailable(format!(
                "keyring {} not accessible",
                gnupg_dir.display()
            ));
        }
    };

    for (sig, payload) in &sig_pairs {
        let out = Command::new("gpg")
            .env("GNUPGHOME", &effective_gnupg)
            .args(["--batch", "--verify"])
            .arg(sig)
            .arg(payload)
            .stdin(Stdio::null())
            .output();
        match out {
            Ok(o) if o.status.success() => {}
            Ok(o) => {
                let msg = String::from_utf8_lossy(&o.stderr).trim().to_owned();
                drop(ephemeral_gpg);
                return SignatureStatus::Invalid(msg);
            }
            Err(e) => {
                drop(ephemeral_gpg);
                return SignatureStatus::KeyringUnavailable(format!("gpg exec failed: {e}"));
            }
        }
    }

    drop(ephemeral_gpg);
    SignatureStatus::Verified
}

/// Detects container format (GPKG vs XPAK) and extracts all metadata key/value entries.
pub fn read_binpkg_metadata(path: &Path) -> Result<BinPkgHeader, RepoError> {
    let name = path.to_string_lossy();
    if name.ends_with(".gpkg.tar") {
        read_gpkg_metadata(path)
    } else {
        read_xpak_metadata(path)
    }
}

/// Extracts the filesystem image payload of a GPKG or XPAK package into `dest_dir`.
pub fn unpack_binpkg_image(path: &Path, dest_dir: &Path) -> Result<(), RepoError> {
    fs::create_dir_all(dest_dir).map_err(|source| RepoError::Io {
        path: dest_dir.to_path_buf(),
        source,
    })?;
    if path.to_string_lossy().ends_with(".gpkg.tar") {
        unpack_gpkg_image(path, dest_dir)
    } else {
        unpack_xpak_image(path, dest_dir)
    }
}

fn read_gpkg_metadata(path: &Path) -> Result<BinPkgHeader, RepoError> {
    let file = File::open(path).map_err(|source| RepoError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let mut outer = Archive::new(file);
    let mut has_marker = false;
    let mut metadata = FxHashMap::default();

    for entry in outer.entries().map_err(|source| RepoError::Io {
        path: path.to_path_buf(),
        source,
    })? {
        let mut entry = entry.map_err(|source| RepoError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        let ep = entry
            .path()
            .map_err(|source| RepoError::Io {
                path: path.to_path_buf(),
                source,
            })?
            .to_string_lossy()
            .into_owned();
        let fname = ep.rsplit('/').next().unwrap_or(&ep);
        if fname == "gpkg-1" {
            has_marker = true;
            continue;
        }
        if fname.starts_with("metadata.tar") {
            let mut raw = Vec::new();
            entry
                .read_to_end(&mut raw)
                .map_err(|source| RepoError::Io {
                    path: path.to_path_buf(),
                    source,
                })?;
            let decoded = decompress_by_ext(fname, &raw).map_err(|e| RepoError::InvalidBinPkg {
                path: path.to_path_buf(),
                msg: e.to_string(),
            })?;
            let mut inner = Archive::new(Cursor::new(decoded));
            for m in inner.entries().map_err(|source| RepoError::Io {
                path: path.to_path_buf(),
                source,
            })? {
                let mut m = m.map_err(|source| RepoError::Io {
                    path: path.to_path_buf(),
                    source,
                })?;
                if !m.header().entry_type().is_file() {
                    continue;
                }
                let mp = m.path().ok().map(|p| p.to_string_lossy().into_owned());
                if let Some(mp) = mp {
                    let key = mp.rsplit('/').next().unwrap_or(&mp).to_owned();
                    let mut val = Vec::new();
                    let _ = m.read_to_end(&mut val);
                    metadata.insert(key, val);
                }
            }
        }
    }

    if !has_marker {
        return Err(RepoError::InvalidBinPkg {
            path: path.to_path_buf(),
            msg: "missing gpkg-1 format marker".to_owned(),
        });
    }

    Ok(BinPkgHeader {
        format: BinPkgFormat::Gpkg,
        metadata,
    })
}

fn unpack_gpkg_image(path: &Path, dest_dir: &Path) -> Result<(), RepoError> {
    let file = File::open(path).map_err(|source| RepoError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let mut outer = Archive::new(file);
    for entry in outer.entries().map_err(|source| RepoError::Io {
        path: path.to_path_buf(),
        source,
    })? {
        let mut entry = entry.map_err(|source| RepoError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        let ep = entry
            .path()
            .map_err(|source| RepoError::Io {
                path: path.to_path_buf(),
                source,
            })?
            .to_string_lossy()
            .into_owned();
        let fname = ep.rsplit('/').next().unwrap_or(&ep);
        if fname.starts_with("image.tar") {
            let mut raw = Vec::new();
            entry
                .read_to_end(&mut raw)
                .map_err(|source| RepoError::Io {
                    path: path.to_path_buf(),
                    source,
                })?;
            let decoded = decompress_by_ext(fname, &raw).map_err(|e| RepoError::InvalidBinPkg {
                path: path.to_path_buf(),
                msg: e.to_string(),
            })?;
            let mut inner = Archive::new(Cursor::new(decoded));
            inner.set_preserve_permissions(true);
            inner.set_preserve_mtime(true);
            inner.unpack(dest_dir).map_err(|source| RepoError::Io {
                path: dest_dir.to_path_buf(),
                source,
            })?;
            return Ok(());
        }
    }
    Err(RepoError::InvalidBinPkg {
        path: path.to_path_buf(),
        msg: "missing image.tar.* member in GPKG".to_owned(),
    })
}

/// Parses legacy XPAK trailer (`XPAKPACK <index_len> <data_len> <index> <data> XPAKSTOP <offset> STOP`).
fn read_xpak_metadata(path: &Path) -> Result<BinPkgHeader, RepoError> {
    let mut file = File::open(path).map_err(|source| RepoError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let total_len = file
        .metadata()
        .map_err(|source| RepoError::Io {
            path: path.to_path_buf(),
            source,
        })?
        .len();
    if total_len < 32 {
        return Err(RepoError::InvalidBinPkg {
            path: path.to_path_buf(),
            msg: "file too small for XPAK trailer".to_owned(),
        });
    }

    // Last 8 bytes: 4-byte big-endian XPAK offset + "STOP"
    file.seek(SeekFrom::End(-8))
        .map_err(|source| RepoError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    let mut tail = [0u8; 8];
    file.read_exact(&mut tail).map_err(|source| RepoError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    if &tail[4..8] != b"STOP" {
        return Err(RepoError::InvalidBinPkg {
            path: path.to_path_buf(),
            msg: "missing XPAK STOP trailer".to_owned(),
        });
    }
    let xpak_len = u64::from(u32::from_be_bytes([tail[0], tail[1], tail[2], tail[3]]));
    let xpak_start =
        total_len
            .checked_sub(xpak_len + 8)
            .ok_or_else(|| RepoError::InvalidBinPkg {
                path: path.to_path_buf(),
                msg: "corrupt XPAK offset".to_owned(),
            })?;

    file.seek(SeekFrom::Start(xpak_start))
        .map_err(|source| RepoError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    let mut buf = vec![0u8; xpak_len as usize];
    file.read_exact(&mut buf).map_err(|source| RepoError::Io {
        path: path.to_path_buf(),
        source,
    })?;

    if buf.len() < 16 || &buf[0..8] != b"XPAKPACK" {
        return Err(RepoError::InvalidBinPkg {
            path: path.to_path_buf(),
            msg: "missing XPAKPACK header".to_owned(),
        });
    }
    let index_len = u32::from_be_bytes([buf[8], buf[9], buf[10], buf[11]]) as usize;
    let data_len = u32::from_be_bytes([buf[12], buf[13], buf[14], buf[15]]) as usize;
    if 16 + index_len + data_len > buf.len() {
        return Err(RepoError::InvalidBinPkg {
            path: path.to_path_buf(),
            msg: "XPAK lengths exceed buffer".to_owned(),
        });
    }

    let index_slice = &buf[16..16 + index_len];
    let data_slice = &buf[16 + index_len..16 + index_len + data_len];
    let mut metadata = FxHashMap::default();
    let mut pos = 0;

    while pos + 4 <= index_slice.len() {
        let name_len = u32::from_be_bytes([
            index_slice[pos],
            index_slice[pos + 1],
            index_slice[pos + 2],
            index_slice[pos + 3],
        ]) as usize;
        pos += 4;
        if pos + name_len + 8 > index_slice.len() {
            break;
        }
        let key = String::from_utf8_lossy(&index_slice[pos..pos + name_len]).into_owned();
        pos += name_len;
        let data_off = u32::from_be_bytes([
            index_slice[pos],
            index_slice[pos + 1],
            index_slice[pos + 2],
            index_slice[pos + 3],
        ]) as usize;
        let item_len = u32::from_be_bytes([
            index_slice[pos + 4],
            index_slice[pos + 5],
            index_slice[pos + 6],
            index_slice[pos + 7],
        ]) as usize;
        pos += 8;
        if data_off + item_len <= data_slice.len() {
            metadata.insert(key, data_slice[data_off..data_off + item_len].to_vec());
        }
    }

    Ok(BinPkgHeader {
        format: BinPkgFormat::Xpak,
        metadata,
    })
}

fn unpack_xpak_image(path: &Path, dest_dir: &Path) -> Result<(), RepoError> {
    let file = File::open(path).map_err(|source| RepoError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let decoder = BzDecoder::new(file);
    let mut archive = Archive::new(decoder);
    archive.set_preserve_permissions(true);
    archive.set_preserve_mtime(true);
    archive.unpack(dest_dir).map_err(|source| RepoError::Io {
        path: dest_dir.to_path_buf(),
        source,
    })?;
    Ok(())
}

fn decompress_by_ext(filename: &str, data: &[u8]) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    let ext = Path::new(filename)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    match ext.as_deref() {
        Some("zst") => {
            zstd::stream::Decoder::new(Cursor::new(data))?.read_to_end(&mut out)?;
        }
        Some("gz") => {
            GzDecoder::new(Cursor::new(data)).read_to_end(&mut out)?;
        }
        Some("bz2") => {
            BzDecoder::new(Cursor::new(data)).read_to_end(&mut out)?;
        }
        Some("xz") => {
            XzReader::new(Cursor::new(data), true).read_to_end(&mut out)?;
        }
        Some("tar") => {
            out.extend_from_slice(data);
        }
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unsupported binpkg compression: {filename}"),
            ));
        }
    }
    Ok(out)
}

/// GLEP 78 GPKG writer producing Portage-compatible `.gpkg.tar` packages with zstd compression.
#[derive(Debug)]
pub struct GpkgBuilder {
    base_name: String,
    metadata: Vec<(String, Vec<u8>)>,
}

impl GpkgBuilder {
    pub fn new(pf: &str, build_id: Option<u64>) -> Self {
        let base_name = match build_id {
            Some(id) => format!("{pf}-{id}"),
            None => pf.to_owned(),
        };
        Self {
            base_name,
            metadata: Vec::new(),
        }
    }

    pub fn add_metadata(&mut self, name: impl Into<String>, content: impl Into<Vec<u8>>) {
        self.metadata.push((name.into(), content.into()));
    }

    /// Packs `image_dir` (`${D}`) and accumulated metadata into a GLEP 78 `.gpkg.tar` file.
    pub fn build(&self, image_dir: &Path, output_path: &Path) -> Result<(), RepoError> {
        if let Some(parent) = output_path.parent() {
            fs::create_dir_all(parent).map_err(|source| RepoError::Io {
                path: parent.to_path_buf(),
                source,
            })?;
        }

        // 1. Build inner `metadata.tar.zst`
        let meta_tar_zst = {
            let mut raw_tar = Vec::new();
            {
                let mut tb = Builder::new(&mut raw_tar);
                for (name, bytes) in &self.metadata {
                    let mut hdr = Header::new_ustar();
                    hdr.set_size(bytes.len() as u64);
                    hdr.set_mode(0o644);
                    hdr.set_cksum();
                    tb.append_data(&mut hdr, format!("metadata/{name}"), bytes.as_slice())
                        .map_err(|source| RepoError::Io {
                            path: output_path.to_path_buf(),
                            source,
                        })?;
                }
                tb.finish().map_err(|source| RepoError::Io {
                    path: output_path.to_path_buf(),
                    source,
                })?;
            }
            zstd::stream::encode_all(Cursor::new(raw_tar), 3).map_err(|source| RepoError::Io {
                path: output_path.to_path_buf(),
                source,
            })?
        };

        // 2. Build inner `image.tar.zst`
        let img_tar_zst = {
            let mut raw_tar = Vec::new();
            {
                let mut tb = Builder::new(&mut raw_tar);
                tb.follow_symlinks(false);
                tb.append_dir_all("image", image_dir)
                    .map_err(|source| RepoError::Io {
                        path: image_dir.to_path_buf(),
                        source,
                    })?;
                tb.finish().map_err(|source| RepoError::Io {
                    path: output_path.to_path_buf(),
                    source,
                })?;
            }
            zstd::stream::encode_all(Cursor::new(raw_tar), 3).map_err(|source| RepoError::Io {
                path: output_path.to_path_buf(),
                source,
            })?
        };

        // 3. Build GLEP 78 `Manifest`
        let (meta_b2, meta_s512) = compute_bytes_digests(&meta_tar_zst);
        let (img_b2, img_s512) = compute_bytes_digests(&img_tar_zst);
        let manifest = format!(
            "DATA metadata.tar.zst {} BLAKE2B {} SHA512 {}\nDATA image.tar.zst {} BLAKE2B {} SHA512 {}\n",
            meta_tar_zst.len(),
            meta_b2,
            meta_s512,
            img_tar_zst.len(),
            img_b2,
            img_s512,
        );

        // 4. Write outer uncompressed ustar container in GLEP 78 member order
        let out_file = File::create(output_path).map_err(|source| RepoError::Io {
            path: output_path.to_path_buf(),
            source,
        })?;
        let mut outer = Builder::new(out_file);

        let append_bytes =
            |builder: &mut Builder<File>, rel: &str, data: &[u8]| -> io::Result<()> {
                let mut hdr = Header::new_ustar();
                hdr.set_size(data.len() as u64);
                hdr.set_mode(0o644);
                hdr.set_cksum();
                builder.append_data(&mut hdr, format!("{}/{rel}", self.base_name), data)
            };

        append_bytes(&mut outer, "gpkg-1", &[]).map_err(|source| RepoError::Io {
            path: output_path.to_path_buf(),
            source,
        })?;
        append_bytes(&mut outer, "metadata.tar.zst", &meta_tar_zst).map_err(|source| {
            RepoError::Io {
                path: output_path.to_path_buf(),
                source,
            }
        })?;
        append_bytes(&mut outer, "image.tar.zst", &img_tar_zst).map_err(|source| {
            RepoError::Io {
                path: output_path.to_path_buf(),
                source,
            }
        })?;
        append_bytes(&mut outer, "Manifest", manifest.as_bytes()).map_err(|source| {
            RepoError::Io {
                path: output_path.to_path_buf(),
                source,
            }
        })?;

        let mut f = outer.into_inner().map_err(|source| RepoError::Io {
            path: output_path.to_path_buf(),
            source,
        })?;
        f.flush().map_err(|source| RepoError::Io {
            path: output_path.to_path_buf(),
            source,
        })?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn gpkg_build_and_read_roundtrip() {
        let dir = tempdir().unwrap();
        let img = dir.path().join("image");
        fs::create_dir_all(img.join("usr/bin")).unwrap();
        fs::write(img.join("usr/bin/demo"), b"#!/bin/sh\necho hi\n").unwrap();

        let out = dir.path().join("demo-1.0.gpkg.tar");
        let mut builder = GpkgBuilder::new("demo-1.0", Some(1));
        builder.add_metadata("PF", b"demo-1.0".to_vec());
        builder.add_metadata("SLOT", b"0".to_vec());
        builder.build(&img, &out).unwrap();

        let hdr = read_binpkg_metadata(&out).unwrap();
        assert_eq!(hdr.format, BinPkgFormat::Gpkg);
        assert_eq!(hdr.get_str("PF").as_deref(), Some("demo-1.0"));
        assert_eq!(hdr.get_str("SLOT").as_deref(), Some("0"));

        let extracted = dir.path().join("extracted");
        unpack_binpkg_image(&out, &extracted).unwrap();
        assert!(extracted.join("image/usr/bin/demo").is_file());
    }

    #[test]
    fn binhost_index_prefers_newest_build_id_within_priority_order() {
        let packages_raw = "\
VERSION: 1

CPV: sys-apps/ripgrep-15.2.0
SLOT: 0
BUILD_ID: 1
BUILD_TIME: 100
SIZE: 1000
PATH: sys-apps/ripgrep/ripgrep-15.2.0-1.gpkg.tar
USE: pcre
IUSE: debug +pcre

CPV: sys-apps/ripgrep-15.2.0
SLOT: 0
BUILD_ID: 2
BUILD_TIME: 200
SIZE: 1001
PATH: sys-apps/ripgrep/ripgrep-15.2.0-2.gpkg.tar
USE: pcre
IUSE: debug +pcre
";
        let mut by_cpv: FxHashMap<Cpv, Vec<BinPkgIndexEntry>> = FxHashMap::default();
        for e in parse_packages_index(packages_raw, "gentoo-official") {
            by_cpv.entry(e.cpv.clone()).or_default().push(e);
        }
        let idx = BinHostIndex { by_cpv };
        let cpv: Cpv = "sys-apps/ripgrep-15.2.0".parse().unwrap();
        let eff_use: FxHashSet<CompactString> =
            [CompactString::const_new("pcre")].into_iter().collect();
        let iuse = vec![
            CompactString::const_new("debug"),
            CompactString::const_new("+pcre"),
        ];
        let matched = idx.find_all_matching(&cpv, &eff_use, &iuse);
        assert_eq!(matched.len(), 2);
        assert_eq!(matched[0].build_id, Some(2));
        assert_eq!(matched[1].build_id, Some(1));
    }
}
