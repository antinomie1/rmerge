use std::fs;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use compact_str::CompactString;
use rayon::prelude::*;
use rkyv::{Archive, Deserialize, Serialize};
use rmerge_config::{PortageConfig, RepoConfig};
use rmerge_pms::{Atom, Cpv, Md5Cache};
use rustc_hash::FxHashMap;

use crate::RepoError;

const CACHE_MAGIC: u32 = 0x524D_5247; // "RMRG"
const CACHE_SCHEMA_VERSION: u32 = 1;

/// Indexed ebuild record combining identity, repository origin, and parsed `md5-cache` metadata.
#[derive(Debug, Clone, Archive, Serialize, Deserialize)]
pub struct EbuildRecord {
    pub repo: CompactString,
    pub cpv: Cpv,
    pub meta: Md5Cache,
}

impl EbuildRecord {
    /// Path to the `.ebuild` script inside its repository root.
    pub fn ebuild_path(&self, repo_root: &Path) -> PathBuf {
        repo_root
            .join(self.cpv.category.as_str())
            .join(self.cpv.package.as_str())
            .join(format!("{}.ebuild", self.cpv.pf()))
    }

    /// Path to the `Manifest` file for this package directory.
    pub fn manifest_path(&self, repo_root: &Path) -> PathBuf {
        repo_root
            .join(self.cpv.category.as_str())
            .join(self.cpv.package.as_str())
            .join("Manifest")
    }
}

/// Stamp identifying whether cached repository metadata is still up to date.
#[derive(Debug, Clone, PartialEq, Eq, Archive, Serialize, Deserialize)]
pub struct RepoStamp {
    pub name: CompactString,
    pub location: String,
    pub marker: String,
}

/// Serializable payload persisted in `/var/cache/rmerge/index.rkyv`.
#[derive(Debug, Clone, Archive, Serialize, Deserialize)]
struct CachedIndex {
    magic: u32,
    schema: u32,
    stamps: Vec<RepoStamp>,
    records: Vec<EbuildRecord>,
}

/// High-speed in-memory index across all configured Gentoo ebuild repositories.
#[derive(Debug, Default)]
pub struct RepoIndex {
    pub records: Vec<EbuildRecord>,
    /// Lookup from `"category/package"` -> indices in `records` (sorted newest first).
    by_key: FxHashMap<CompactString, Vec<usize>>,
    /// Lookup from bare package name -> matching `"category/package"` keys (for short CLI queries).
    by_name: FxHashMap<CompactString, Vec<CompactString>>,
    /// Repository root directory lookup by repo name.
    repo_roots: FxHashMap<CompactString, PathBuf>,
}

impl RepoIndex {
    /// Loads repository index from fast `rkyv` cache if valid, otherwise rebuilds in parallel
    /// from `metadata/md5-cache` and refreshes the binary cache.
    pub fn load_or_build(config: &PortageConfig) -> Result<Self, RepoError> {
        let stamps: Vec<RepoStamp> = config
            .repos
            .repos
            .values()
            .map(compute_repo_stamp)
            .collect();

        for cache_path in cache_candidate_paths(config) {
            if let Some(records) = try_load_cache(&cache_path, &stamps) {
                return Ok(Self::from_records(records, config));
            }
        }

        let records = scan_all_repos(config);
        for cache_path in cache_candidate_paths(config) {
            if save_cache(&cache_path, &stamps, &records).is_ok() {
                break;
            }
        }
        Ok(Self::from_records(records, config))
    }

    /// Forces a fresh parallel scan of all repositories and updates the binary cache.
    pub fn rebuild(config: &PortageConfig) -> Result<Self, RepoError> {
        let stamps: Vec<RepoStamp> = config
            .repos
            .repos
            .values()
            .map(compute_repo_stamp)
            .collect();
        let records = scan_all_repos(config);
        for cache_path in cache_candidate_paths(config) {
            if save_cache(&cache_path, &stamps, &records).is_ok() {
                break;
            }
        }
        Ok(Self::from_records(records, config))
    }

    /// Builds an in-memory index from raw records (useful for tests).
    pub fn from_records(records: Vec<EbuildRecord>, config: &PortageConfig) -> Self {
        let mut by_key: FxHashMap<CompactString, Vec<usize>> = FxHashMap::default();
        let mut by_name: FxHashMap<CompactString, Vec<CompactString>> = FxHashMap::default();

        for (idx, rec) in records.iter().enumerate() {
            let key = rec.cpv.key();
            let entry = by_key.entry(key.clone()).or_default();
            if entry.is_empty() {
                by_name
                    .entry(rec.cpv.package.clone())
                    .or_default()
                    .push(key);
            }
            entry.push(idx);
        }

        // Sort versions descending within each category/package so newest candidates come first.
        for indices in by_key.values_mut() {
            indices.sort_by(|&a, &b| records[b].cpv.version.cmp(&records[a].cpv.version));
        }

        let repo_roots = config
            .repos
            .repos
            .values()
            .map(|r| (r.name.clone(), r.location.clone()))
            .collect();

        Self {
            records,
            by_key,
            by_name,
            repo_roots,
        }
    }

    pub fn len(&self) -> usize {
        self.records.len()
    }

    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    pub fn package_count(&self) -> usize {
        self.by_key.len()
    }

    pub fn repo_root(&self, repo: &str) -> Option<&Path> {
        self.repo_roots.get(repo).map(PathBuf::as_path)
    }

    /// Returns all indexed versions for `"category/package"`, sorted newest first.
    pub fn versions_for(&self, key: &str) -> impl Iterator<Item = &EbuildRecord> + use<'_> {
        self.by_key
            .get(key)
            .into_iter()
            .flat_map(|idxs| idxs.iter().map(|&i| &self.records[i]))
    }

    /// Resolves a bare package name (e.g. `"ripgrep"`) into matching `"category/package"` keys.
    pub fn resolve_short_name(&self, name: &str) -> &[CompactString] {
        self.by_name.get(name).map_or(&[], Vec::as_slice)
    }

    /// Finds all records matching an `Atom` (ignoring mask/keywords).
    pub fn find_matching<'a>(&'a self, atom: &'a Atom) -> Vec<&'a EbuildRecord> {
        if atom.category != "*" && atom.package != "*" {
            let key = atom.key();
            return self
                .versions_for(&key)
                .filter(|r| atom.matches_pkg(&r.cpv, &r.meta.slot, Some(&r.repo)))
                .collect();
        }
        self.records
            .iter()
            .filter(|r| atom.matches_pkg(&r.cpv, &r.meta.slot, Some(&r.repo)))
            .collect()
    }

    /// Substring search across package keys and descriptions, returning one newest record per package.
    pub fn search(&self, query: &str, search_desc: bool) -> Vec<&EbuildRecord> {
        let needle = query.to_ascii_lowercase();
        let mut hits: Vec<&EbuildRecord> = self
            .by_key
            .par_iter()
            .filter_map(|(key, idxs)| {
                let newest = &self.records[*idxs.first()?];
                let in_key = key.to_ascii_lowercase().contains(&needle);
                let in_desc = search_desc
                    && newest
                        .meta
                        .description
                        .to_ascii_lowercase()
                        .contains(&needle);
                (in_key || in_desc).then_some(newest)
            })
            .collect();
        hits.sort_by_key(|a| a.cpv.key());
        hits
    }
}

fn scan_all_repos(config: &PortageConfig) -> Vec<EbuildRecord> {
    let mut all = Vec::with_capacity(32_768);
    for repo in config.repos.repos.values() {
        let mut recs = scan_single_repo(repo);
        all.append(&mut recs);
    }
    all
}

fn scan_single_repo(repo: &RepoConfig) -> Vec<EbuildRecord> {
    let cache_dir = repo.location.join("metadata/md5-cache");
    if !cache_dir.is_dir() {
        return scan_uncached_overlay(repo);
    }

    // `metadata/md5-cache` is strictly 2 levels deep: `<category>/<pf>`.
    let Ok(cat_entries) = fs::read_dir(&cache_dir) else {
        return Vec::new();
    };
    let categories: Vec<(CompactString, PathBuf)> = cat_entries
        .filter_map(Result::ok)
        .filter_map(|e| {
            let path = e.path();
            if !path.is_dir() {
                return None;
            }
            let name = e.file_name().into_string().ok()?;
            if name.starts_with('.') {
                return None;
            }
            Some((CompactString::new(&name), path))
        })
        .collect();

    let repo_name = &repo.name;
    categories
        .par_iter()
        .flat_map_iter(|(cat, cat_dir)| {
            let mut local = Vec::new();
            let Ok(files) = fs::read_dir(cat_dir) else {
                return local;
            };
            for entry in files.filter_map(Result::ok) {
                let Ok(fname) = entry.file_name().into_string() else {
                    continue;
                };
                if fname.starts_with('.') {
                    continue;
                }
                let Some((pkg, version)) = rmerge_pms::atom::split_pv(&fname) else {
                    continue;
                };
                let Ok(bytes) = fs::read(entry.path()) else {
                    continue;
                };
                let Ok(meta) = Md5Cache::parse(&bytes) else {
                    continue;
                };
                local.push(EbuildRecord {
                    repo: repo_name.clone(),
                    cpv: Cpv {
                        category: cat.clone(),
                        package: CompactString::new(pkg),
                        version,
                    },
                    meta,
                });
            }
            local
        })
        .collect()
}

fn compute_repo_stamp(repo: &RepoConfig) -> RepoStamp {
    let ts_file = repo.location.join("metadata/timestamp.chk");
    let marker = if let Ok(s) = fs::read_to_string(&ts_file) {
        s.trim().to_owned()
    } else if let Ok(head) = fs::read_to_string(repo.location.join(".git/HEAD")) {
        let head = head.trim();
        if let Some(ref_path) = head.strip_prefix("ref: ") {
            fs::read_to_string(repo.location.join(".git").join(ref_path))
                .map_or_else(|_| head.to_owned(), |s| s.trim().to_owned())
        } else {
            head.to_owned()
        }
    } else {
        fs::metadata(repo.location.join("metadata/md5-cache"))
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or_else(String::new, |d| {
                format!("{}:{}", d.as_secs(), d.subsec_nanos())
            })
    };

    RepoStamp {
        name: repo.name.clone(),
        location: repo.location.to_string_lossy().into_owned(),
        marker,
    }
}

fn try_load_cache(path: &Path, expected_stamps: &[RepoStamp]) -> Option<Vec<EbuildRecord>> {
    let bytes = fs::read(path).ok()?;
    let archived = rkyv::access::<ArchivedCachedIndex, rkyv::rancor::Error>(&bytes).ok()?;
    if archived.magic != CACHE_MAGIC || archived.schema != CACHE_SCHEMA_VERSION {
        return None;
    }
    let cached: CachedIndex =
        rkyv::deserialize::<CachedIndex, rkyv::rancor::Error>(archived).ok()?;
    if cached.stamps != expected_stamps {
        return None;
    }
    Some(cached.records)
}

fn cache_candidate_paths(config: &PortageConfig) -> Vec<PathBuf> {
    let mut paths = vec![config.paths.rmerge_cache_dir().join("index.rkyv")];
    if config.paths.root == Path::new("/") {
        if let Ok(xdg) = std::env::var("XDG_CACHE_HOME")
            && !xdg.is_empty()
        {
            paths.push(PathBuf::from(xdg).join("rmerge/index.rkyv"));
        } else if let Ok(home) = std::env::var("HOME")
            && !home.is_empty()
        {
            paths.push(PathBuf::from(home).join(".cache/rmerge/index.rkyv"));
        }
    }
    paths
}

/// Fast fallback scanner for local overlays that do not carry `metadata/md5-cache`.
fn scan_uncached_overlay(repo: &RepoConfig) -> Vec<EbuildRecord> {
    let Ok(entries) = fs::read_dir(&repo.location) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for cat_entry in entries.filter_map(Result::ok) {
        let cat_path = cat_entry.path();
        if !cat_path.is_dir() {
            continue;
        }
        let Ok(cat_name) = cat_entry.file_name().into_string() else {
            continue;
        };
        if !cat_name.contains('-') || cat_name.starts_with('.') {
            continue;
        }
        let Ok(pkgs) = fs::read_dir(&cat_path) else {
            continue;
        };
        for pkg_entry in pkgs.filter_map(Result::ok) {
            let pkg_path = pkg_entry.path();
            if !pkg_path.is_dir() {
                continue;
            }
            let Ok(files) = fs::read_dir(&pkg_path) else {
                continue;
            };
            for file in files.filter_map(Result::ok) {
                let Ok(fname) = file.file_name().into_string() else {
                    continue;
                };
                let Some(pf) = fname.strip_suffix(".ebuild") else {
                    continue;
                };
                let Some((pkg, version)) = rmerge_pms::atom::split_pv(pf) else {
                    continue;
                };
                let meta = parse_ebuild_header_fallback(&file.path());
                out.push(EbuildRecord {
                    repo: repo.name.clone(),
                    cpv: Cpv {
                        category: CompactString::new(&cat_name),
                        package: CompactString::new(pkg),
                        version,
                    },
                    meta,
                });
            }
        }
    }
    out
}

fn parse_ebuild_header_fallback(path: &Path) -> Md5Cache {
    let mut meta = Md5Cache::default();
    let Ok(raw) = fs::read_to_string(path) else {
        return meta;
    };
    let mut vars = rustc_hash::FxHashMap::default();
    let _ = rmerge_config::shell_vars::parse_str_into(&raw, path.parent(), &mut vars, false);
    if let Some(v) = vars.get("EAPI")
        && let Ok(e) = v.parse()
    {
        meta.eapi = e;
    }
    if let Some(v) = vars.get("SLOT")
        && let Ok(s) = v.parse()
    {
        meta.slot = s;
    }
    if let Some(v) = vars.get("DESCRIPTION") {
        v.clone_into(&mut meta.description);
    }
    if let Some(v) = vars.get("HOMEPAGE") {
        v.clone_into(&mut meta.homepage);
    }
    if let Some(v) = vars.get("LICENSE") {
        v.clone_into(&mut meta.license);
    }
    if let Some(v) = vars.get("KEYWORDS") {
        meta.keywords = v.split_whitespace().map(CompactString::new).collect();
    }
    if let Some(v) = vars.get("IUSE") {
        meta.iuse = v.split_whitespace().map(CompactString::new).collect();
    }
    if let Some(v) = vars.get("RDEPEND") {
        v.clone_into(&mut meta.rdepend);
    }
    if let Some(v) = vars.get("DEPEND") {
        v.clone_into(&mut meta.depend);
    }
    if let Some(v) = vars.get("BDEPEND") {
        v.clone_into(&mut meta.bdepend);
    }
    meta
}

fn save_cache(
    path: &Path,
    stamps: &[RepoStamp],
    records: &[EbuildRecord],
) -> Result<(), RepoError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|source| RepoError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    }
    let payload = CachedIndex {
        magic: CACHE_MAGIC,
        schema: CACHE_SCHEMA_VERSION,
        stamps: stamps.to_vec(),
        records: records.to_vec(),
    };
    let bytes = rkyv::to_bytes::<rkyv::rancor::Error>(&payload)
        .map_err(|e| RepoError::Cache(e.to_string()))?;

    let tmp_path = path.with_extension("rkyv.tmp");
    fs::write(&tmp_path, &bytes).map_err(|source| RepoError::Io {
        path: tmp_path.clone(),
        source,
    })?;
    fs::rename(&tmp_path, path).map_err(|source| RepoError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    Ok(())
}
