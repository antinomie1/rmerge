use std::fs;
use std::io::{Read, Seek, SeekFrom};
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
const CACHE_SCHEMA_VERSION: u32 = 2;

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
    let eclass_dirs: Vec<PathBuf> = config
        .repos
        .repos
        .values()
        .map(|r| r.location.join("eclass"))
        .filter(|p| p.is_dir())
        .collect();
    let edb_dep_root = config.paths.root.join("var/cache/edb/dep");

    let mut all = Vec::with_capacity(36_000);
    for repo in config.repos.repos.values() {
        let mut recs = scan_single_repo(repo, &edb_dep_root, &eclass_dirs);
        all.append(&mut recs);
    }
    all
}

fn scan_single_repo(
    repo: &RepoConfig,
    edb_dep_root: &Path,
    eclass_dirs: &[PathBuf],
) -> Vec<EbuildRecord> {
    let cache_dir = repo.location.join("metadata/md5-cache");
    if !cache_dir.is_dir() {
        return scan_uncached_overlay(repo, edb_dep_root, eclass_dirs);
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

/// Metadata scanner for overlays without `metadata/md5-cache`:
/// 1. Reuses Portage's `/var/cache/edb/dep/<repo_location>/<cat>/<pf>` when present & valid.
/// 2. Falls back to clean-room parallel `/bin/bash` sourcing (with `inherit` eclass expansion)
///    so conditionals like `if [[ ${PV} == 9999 ]]` and eclass-injected `IUSE` evaluate accurately.
fn scan_uncached_overlay(
    repo: &RepoConfig,
    edb_dep_root: &Path,
    eclass_dirs: &[PathBuf],
) -> Vec<EbuildRecord> {
    let Ok(entries) = fs::read_dir(&repo.location) else {
        return Vec::new();
    };
    let mut ebuilds: Vec<(
        CompactString,
        CompactString,
        rmerge_pms::Version,
        String,
        PathBuf,
    )> = Vec::new();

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
                ebuilds.push((
                    CompactString::new(&cat_name),
                    CompactString::new(pkg),
                    version,
                    pf.to_owned(),
                    file.path(),
                ));
            }
        }
    }

    let edb_repo_cache = edb_dep_root.join(
        repo.location
            .strip_prefix("/")
            .unwrap_or(repo.location.as_path()),
    );
    let mut repo_eclasses = Vec::with_capacity(eclass_dirs.len() + 1);
    let own_ec = repo.location.join("eclass");
    if own_ec.is_dir() {
        repo_eclasses.push(own_ec);
    }
    for ec in eclass_dirs {
        if !repo_eclasses.contains(ec) {
            repo_eclasses.push(ec.clone());
        }
    }
    let eclass_path = repo_eclasses
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(":");

    let repo_name = &repo.name;
    ebuilds
        .par_iter()
        .map(|(cat, pkg, version, pf, eb_path)| {
            // Tier 1: reuse Portage edb/dep cache if file exists and MD5 matches current ebuild.
            let edb_entry = edb_repo_cache.join(cat.as_str()).join(pf);
            let meta = try_read_edb_dep_entry(&edb_entry, eb_path)
                .or_else(|| eval_ebuild_metadata_bash(cat, pkg, version, eb_path, &eclass_path))
                .unwrap_or_else(|| parse_ebuild_header_fallback(eb_path));

            EbuildRecord {
                repo: repo_name.clone(),
                cpv: Cpv {
                    category: cat.clone(),
                    package: pkg.clone(),
                    version: version.clone(),
                },
                meta,
            }
        })
        .collect()
}

fn try_read_edb_dep_entry(edb_path: &Path, ebuild_path: &Path) -> Option<Md5Cache> {
    let bytes = fs::read(edb_path).ok()?;
    let meta = Md5Cache::parse(&bytes).ok()?;
    if !meta.md5.is_empty()
        && let Ok(actual_md5) = crate::crypto::compute_file_md5(ebuild_path)
        && !actual_md5.eq_ignore_ascii_case(&meta.md5)
    {
        return None;
    }
    Some(meta)
}

/// Evaluates an ebuild's metadata phase via `/bin/bash` using a minimal clean-room PMS loader.
fn eval_ebuild_metadata_bash(
    cat: &str,
    pkg: &str,
    version: &rmerge_pms::Version,
    ebuild_path: &Path,
    eclass_path: &str,
) -> Option<Md5Cache> {
    const META_EVAL_SCRIPT: &str = r#"
set +e
EAPI=0
INHERITED=""
_E_IUSE="" _E_DEPEND="" _E_RDEPEND="" _E_BDEPEND="" _E_IDEPEND="" _E_PDEPEND="" _E_REQUIRED_USE="" _E_SRC_URI="" _E_LICENSE="" _E_RESTRICT="" _E_PROPERTIES=""
EXPORT_FUNCTIONS() {
    local fn
    for fn in "$@"; do
        eval "${fn}() { ${ECLASS}_${fn} \"\$@\"; }"
    done
}
has() { local n="$1"; shift; local x; for x in "$@"; do [[ "$x" == "$n" ]] && return 0; done; return 1; }
use() { return 1; }
in_iuse() { return 1; }
_rmerge_ver_split() {
    local v="$1"
    _vcomps=("") _vseps=("")
    if [[ "$v" =~ ^([^0-9A-Za-z]*)(.*)$ ]]; then
        _vseps[0]="${BASH_REMATCH[1]}"; v="${BASH_REMATCH[2]}"
    fi
    while [[ -n "$v" ]]; do
        if [[ "$v" =~ ^([0-9]+|[A-Za-z]+)([^0-9A-Za-z]*)(.*)$ ]]; then
            _vcomps+=("${BASH_REMATCH[1]}"); _vseps+=("${BASH_REMATCH[2]}"); v="${BASH_REMATCH[3]}"
        else
            break
        fi
    done
}
_rmerge_parse_ver_range() {
    local range="$1" max="$2"
    if [[ "$range" == *-* ]]; then
        _vstart="${range%-*}"; _vend="${range#*-}"
        [[ -z "$_vstart" ]] && _vstart=1; [[ -z "$_vend" ]] && _vend="$max"
    else
        _vstart="$range"; _vend="$range"
    fi
}
ver_cut() {
    local range="$1" ver="${2:-${PV}}"
    local -a _vcomps=() _vseps=()
    local _vstart=0 _vend=0
    _rmerge_ver_split "$ver"
    local n=$(( ${#_vcomps[@]} - 1 ))
    _rmerge_parse_ver_range "$range" "$n"
    local out="" i
    if (( _vstart == 0 )); then out+="${_vseps[0]}"; _vstart=1; fi
    for (( i = _vstart; i <= _vend && i <= n; i++ )); do
        (( i < 1 )) && continue
        out+="${_vcomps[i]}"
        if (( i < _vend && i < n )); then out+="${_vseps[i]}"
        elif (( i == n && _vend > n )); then out+="${_vseps[n]}"; fi
    done
    printf '%s\n' "$out"
}
ver_rs() {
    local -a args=("$@")
    local ver="${PV}"
    if (( ${#args[@]} % 2 == 1 )); then
        ver="${args[${#args[@]}-1]}"; unset 'args[${#args[@]}-1]'
    fi
    local -a _vcomps=() _vseps=()
    local _vstart=0 _vend=0
    _rmerge_ver_split "$ver"
    local n=$(( ${#_vcomps[@]} - 1 ))
    local idx=0 range repl i
    while (( idx + 1 < ${#args[@]} )); do
        range="${args[idx]}"; repl="${args[idx+1]}"; idx=$(( idx + 2 ))
        _rmerge_parse_ver_range "$range" "$n"
        for (( i = _vstart; i <= _vend && i <= n; i++ )); do
            (( i < 0 )) && continue
            if (( (i == 0 || i == n) )) && [[ -z "${_vseps[i]}" ]]; then continue; fi
            _vseps[i]="$repl"
        done
    done
    local out="${_vseps[0]}"
    for (( i = 1; i <= n; i++ )); do out+="${_vcomps[i]}${_vseps[i]}"; done
    printf '%s\n' "$out"
}
inherit() {
    local ec dir found IFS=':'
    local -a dirs=(${RMERGE_ECLASS_DIRS:-})
    unset IFS
    for ec in "$@"; do
        has "$ec" ${INHERITED} && continue
        found=""
        for dir in "${dirs[@]}"; do
            if [[ -f "${dir}/${ec}.eclass" ]]; then found="${dir}/${ec}.eclass"; break; fi
        done
        [[ -n "$found" ]] || continue
        local ECLASS="$ec"
        INHERITED="${INHERITED:+$INHERITED }${ec}"
        local _sav_iuse="${IUSE:-}" _sav_dep="${DEPEND:-}" _sav_rdep="${RDEPEND:-}" _sav_bdep="${BDEPEND:-}" _sav_idep="${IDEPEND:-}" _sav_pdep="${PDEPEND:-}" _sav_req="${REQUIRED_USE:-}" _sav_uri="${SRC_URI:-}" _sav_lic="${LICENSE:-}" _sav_res="${RESTRICT:-}" _sav_prop="${PROPERTIES:-}"
        IUSE="" DEPEND="" RDEPEND="" BDEPEND="" IDEPEND="" PDEPEND="" REQUIRED_USE="" SRC_URI="" LICENSE="" RESTRICT="" PROPERTIES=""
        source "$found" 2>/dev/null
        [[ -n "${IUSE:-}" ]] && _E_IUSE="${_E_IUSE:+$_E_IUSE }${IUSE}"
        [[ -n "${DEPEND:-}" ]] && _E_DEPEND="${_E_DEPEND:+$_E_DEPEND }${DEPEND}"
        [[ -n "${RDEPEND:-}" ]] && _E_RDEPEND="${_E_RDEPEND:+$_E_RDEPEND }${RDEPEND}"
        [[ -n "${BDEPEND:-}" ]] && _E_BDEPEND="${_E_BDEPEND:+$_E_BDEPEND }${BDEPEND}"
        [[ -n "${IDEPEND:-}" ]] && _E_IDEPEND="${_E_IDEPEND:+$_E_IDEPEND }${IDEPEND}"
        [[ -n "${PDEPEND:-}" ]] && _E_PDEPEND="${_E_PDEPEND:+$_E_PDEPEND }${PDEPEND}"
        [[ -n "${REQUIRED_USE:-}" ]] && _E_REQUIRED_USE="${_E_REQUIRED_USE:+$_E_REQUIRED_USE }${REQUIRED_USE}"
        [[ -n "${SRC_URI:-}" ]] && _E_SRC_URI="${_E_SRC_URI:+$_E_SRC_URI }${SRC_URI}"
        [[ -n "${LICENSE:-}" ]] && _E_LICENSE="${_E_LICENSE:+$_E_LICENSE }${LICENSE}"
        if [[ "${EAPI:-0}" -ge 8 ]]; then
            [[ -n "${RESTRICT:-}" ]] && _E_RESTRICT="${_E_RESTRICT:+$_E_RESTRICT }${RESTRICT}"
            [[ -n "${PROPERTIES:-}" ]] && _E_PROPERTIES="${_E_PROPERTIES:+$_E_PROPERTIES }${PROPERTIES}"
        else
            [[ -n "${RESTRICT:-}" ]] && _E_RESTRICT="${RESTRICT}"
            [[ -n "${PROPERTIES:-}" ]] && _E_PROPERTIES="${PROPERTIES}"
        fi
        IUSE="${_sav_iuse}" DEPEND="${_sav_dep}" RDEPEND="${_sav_rdep}" BDEPEND="${_sav_bdep}" IDEPEND="${_sav_idep}" PDEPEND="${_sav_pdep}" REQUIRED_USE="${_sav_req}" SRC_URI="${_sav_uri}" LICENSE="${_sav_lic}" RESTRICT="${_sav_res}" PROPERTIES="${_sav_prop}"
    done
}
source "$1" 2>/dev/null
IUSE="${_E_IUSE:+$_E_IUSE }${IUSE:-}"
DEPEND="${_E_DEPEND:+$_E_DEPEND }${DEPEND:-}"
RDEPEND="${_E_RDEPEND:+$_E_RDEPEND }${RDEPEND:-}"
BDEPEND="${_E_BDEPEND:+$_E_BDEPEND }${BDEPEND:-}"
IDEPEND="${_E_IDEPEND:+$_E_IDEPEND }${IDEPEND:-}"
PDEPEND="${_E_PDEPEND:+$_E_PDEPEND }${PDEPEND:-}"
REQUIRED_USE="${_E_REQUIRED_USE:+$_E_REQUIRED_USE }${REQUIRED_USE:-}"
SRC_URI="${_E_SRC_URI:+$_E_SRC_URI }${SRC_URI:-}"
LICENSE="${_E_LICENSE:+$_E_LICENSE }${LICENSE:-}"
if [[ "${EAPI:-0}" -ge 8 ]]; then
    RESTRICT="${_E_RESTRICT:+$_E_RESTRICT }${RESTRICT:-}"
    PROPERTIES="${_E_PROPERTIES:+$_E_PROPERTIES }${PROPERTIES:-}"
else
    [[ -z "${RESTRICT:-}" ]] && RESTRICT="${_E_RESTRICT}"
    [[ -z "${PROPERTIES:-}" ]] && PROPERTIES="${_E_PROPERTIES}"
fi
DEFINED_PHASES=""
for _ph in pretend nofetch setup unpack prepare configure compile test install preinst postinst prerm postrm config info; do
    if declare -F "pkg_${_ph}" >/dev/null 2>&1 || declare -F "src_${_ph}" >/dev/null 2>&1; then
        DEFINED_PHASES="${DEFINED_PHASES:+$DEFINED_PHASES }${_ph}"
    fi
done
[[ -z "${DEFINED_PHASES}" ]] && DEFINED_PHASES="-"
for k in EAPI SLOT DESCRIPTION HOMEPAGE LICENSE KEYWORDS IUSE DEPEND RDEPEND BDEPEND IDEPEND PDEPEND REQUIRED_USE SRC_URI RESTRICT PROPERTIES DEFINED_PHASES INHERIT; do
    if [[ "$k" == "INHERIT" ]]; then v="${INHERITED}"; else v="${!k}"; fi
    v="${v//$'\n'/ }"
    v="${v#"${v%%[![:space:]]*}"}"
    v="${v%"${v##*[![:space:]]}"}"
    printf '%s=%s\n' "$k" "$v"
done
"#;

    let pv = version.without_revision().to_string();
    let pr = format!("r{}", version.revision_digits());
    let pvr = version.to_string();
    let p = format!("{pkg}-{pv}");
    let pf = format!("{pkg}-{pvr}");

    let mut out_file = tempfile::tempfile().ok()?;
    let stdout_fd = out_file.try_clone().ok()?;

    let mut child = std::process::Command::new("/bin/bash")
        .args(["-c", META_EVAL_SCRIPT, "_", &ebuild_path.to_string_lossy()])
        .env("CATEGORY", cat)
        .env("PN", pkg)
        .env("PV", &pv)
        .env("PR", &pr)
        .env("PVR", &pvr)
        .env("P", &p)
        .env("PF", &pf)
        .env("RMERGE_ECLASS_DIRS", eclass_path)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::from(stdout_fd))
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let exited_ok = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status.success(),
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break false;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                break false;
            }
        }
    };

    if !exited_ok {
        return None;
    }
    out_file.seek(SeekFrom::Start(0)).ok()?;
    let mut out_bytes = Vec::with_capacity(4096);
    out_file.read_to_end(&mut out_bytes).ok()?;
    Md5Cache::parse(&out_bytes).ok()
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
