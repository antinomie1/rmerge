use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use compact_str::CompactString;
use indexmap::IndexSet;
use rayon::prelude::*;
use rmerge_pms::{Atom, Cpv, Eapi, Slot};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::RepoError;

/// Single line entry from `/var/db/pkg/<cat>/<pf>/CONTENTS`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContentEntry {
    Dir {
        path: PathBuf,
    },
    Obj {
        path: PathBuf,
        md5: String,
        mtime: i64,
    },
    Sym {
        path: PathBuf,
        target: PathBuf,
        mtime: i64,
    },
}

impl ContentEntry {
    pub fn path(&self) -> &Path {
        match self {
            Self::Dir { path } | Self::Obj { path, .. } | Self::Sym { path, .. } => path,
        }
    }

    pub fn parse_line(line: &str) -> Option<Self> {
        let line = line.trim_end_matches(['\r', '\n']);
        if let Some(rest) = line.strip_prefix("dir ") {
            return Some(Self::Dir {
                path: PathBuf::from(rest),
            });
        }
        if let Some(rest) = line.strip_prefix("obj ") {
            // `obj <path> <md5> <mtime>` (path may contain spaces)
            let (head, mtime_str) = rest.rsplit_once(' ')?;
            let (path_str, md5) = head.rsplit_once(' ')?;
            let mtime = mtime_str.parse::<i64>().ok()?;
            return Some(Self::Obj {
                path: PathBuf::from(path_str),
                md5: md5.to_owned(),
                mtime,
            });
        }
        if let Some(rest) = line.strip_prefix("sym ") {
            // `sym <path> -> <target> <mtime>`
            let (head, mtime_str) = rest.rsplit_once(' ')?;
            let (path_str, target_str) = head.rsplit_once(" -> ")?;
            let mtime = mtime_str.parse::<i64>().ok()?;
            return Some(Self::Sym {
                path: PathBuf::from(path_str),
                target: PathBuf::from(target_str),
                mtime,
            });
        }
        None
    }
}

impl fmt::Display for ContentEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Dir { path } => write!(f, "dir {}", path.display()),
            Self::Obj { path, md5, mtime } => write!(f, "obj {} {md5} {mtime}", path.display()),
            Self::Sym {
                path,
                target,
                mtime,
            } => write!(f, "sym {} -> {} {mtime}", path.display(), target.display()),
        }
    }
}

/// Metadata of an installed package in `/var/db/pkg/<cat>/<pf>/`.
#[derive(Debug, Clone)]
pub struct InstalledPkg {
    pub cpv: Cpv,
    pub eapi: Eapi,
    pub slot: Slot,
    pub repository: CompactString,
    pub use_flags: FxHashSet<CompactString>,
    pub iuse: Vec<CompactString>,
    pub rdepend: String,
    pub pdepend: String,
    pub bdepend: String,
    pub idepend: String,
    pub depend: String,
    pub description: String,
    pub counter: u64,
    pub build_id: Option<u64>,
    pub size: u64,
    pub build_time: u64,
    pub needed_elf2: Vec<String>,
    pub provides: String,
    pub requires: String,
    pub vdb_dir: PathBuf,
}

impl InstalledPkg {
    pub fn read_contents(&self) -> Result<Vec<ContentEntry>, RepoError> {
        let path = self.vdb_dir.join("CONTENTS");
        let raw = fs::read_to_string(&path).map_err(|source| RepoError::Io { path, source })?;
        Ok(raw.lines().filter_map(ContentEntry::parse_line).collect())
    }
}

/// In-memory view of `/var/db/pkg` (Portage VDB).
#[derive(Debug, Default)]
pub struct Vdb {
    pub packages: Vec<InstalledPkg>,
    by_key: FxHashMap<CompactString, Vec<usize>>,
    by_cpv: FxHashMap<Cpv, usize>,
    max_counter: u64,
}

impl Vdb {
    /// Scans `/var/db/pkg` in parallel using `rayon`.
    pub fn load(vdb_root: &Path) -> Result<Self, RepoError> {
        if !vdb_root.is_dir() {
            return Ok(Self::default());
        }

        let categories: Vec<(CompactString, PathBuf)> = fs::read_dir(vdb_root)
            .map_err(|source| RepoError::Io {
                path: vdb_root.to_path_buf(),
                source,
            })?
            .filter_map(Result::ok)
            .filter_map(|e| {
                let p = e.path();
                if !p.is_dir() {
                    return None;
                }
                let name = e.file_name().into_string().ok()?;
                if name.starts_with('.') {
                    return None;
                }
                Some((CompactString::new(&name), p))
            })
            .collect();

        let packages: Vec<InstalledPkg> = categories
            .par_iter()
            .flat_map_iter(|(cat, cat_dir)| {
                let mut local = Vec::new();
                let Ok(entries) = fs::read_dir(cat_dir) else {
                    return local;
                };
                for e in entries.filter_map(Result::ok) {
                    let pkg_dir = e.path();
                    if !pkg_dir.is_dir() {
                        continue;
                    }
                    let Ok(pf) = e.file_name().into_string() else {
                        continue;
                    };
                    if pf.starts_with('.') || pf.starts_with("-MERGING-") {
                        continue;
                    }
                    let Some((pkg, version)) = rmerge_pms::atom::split_pv(&pf) else {
                        continue;
                    };
                    let cpv = Cpv {
                        category: cat.clone(),
                        package: CompactString::new(pkg),
                        version,
                    };
                    local.push(read_vdb_entry(cpv, pkg_dir));
                }
                local
            })
            .collect();

        Ok(Self::from_packages(packages))
    }

    pub fn from_packages(packages: Vec<InstalledPkg>) -> Self {
        let mut by_key: FxHashMap<CompactString, Vec<usize>> = FxHashMap::default();
        let mut by_cpv = FxHashMap::default();
        let mut max_counter = 0u64;

        for (idx, pkg) in packages.iter().enumerate() {
            max_counter = max_counter.max(pkg.counter);
            by_key.entry(pkg.cpv.key()).or_default().push(idx);
            by_cpv.insert(pkg.cpv.clone(), idx);
        }

        Self {
            packages,
            by_key,
            by_cpv,
            max_counter,
        }
    }

    pub fn len(&self) -> usize {
        self.packages.len()
    }

    pub fn is_empty(&self) -> bool {
        self.packages.is_empty()
    }

    pub fn next_counter(&self) -> u64 {
        self.max_counter + 1
    }

    pub fn get_cpv(&self, cpv: &Cpv) -> Option<&InstalledPkg> {
        self.by_cpv.get(cpv).map(|&i| &self.packages[i])
    }

    pub fn installed_for(&self, key: &str) -> impl Iterator<Item = &InstalledPkg> + use<'_> {
        self.by_key
            .get(key)
            .into_iter()
            .flat_map(|idxs| idxs.iter().map(|&i| &self.packages[i]))
    }

    /// Returns all installed packages matching `atom` (used by `has_version` / `best_version`).
    pub fn find_matching<'a>(&'a self, atom: &'a Atom) -> Vec<&'a InstalledPkg> {
        let candidates: Box<dyn Iterator<Item = &InstalledPkg> + '_> =
            if atom.category != "*" && atom.package != "*" {
                Box::new(self.installed_for(&atom.key()))
            } else {
                Box::new(self.packages.iter())
            };

        let mut matched: Vec<&InstalledPkg> = candidates
            .filter(|pkg| {
                if !atom.matches_pkg(&pkg.cpv, &pkg.slot, Some(&pkg.repository)) {
                    return false;
                }
                atom.use_deps.iter().all(|ud| {
                    let in_iuse = pkg
                        .iuse
                        .iter()
                        .any(|i| i.trim_start_matches(['+', '-']) == ud.flag.as_str())
                        || pkg.use_flags.contains(&ud.flag);
                    let state = in_iuse.then(|| pkg.use_flags.contains(&ud.flag));
                    ud.is_satisfied(state, false)
                })
            })
            .collect();
        matched.sort_by(|a, b| b.cpv.version.cmp(&a.cpv.version));
        matched
    }

    /// Builds a map from absolute file path -> owning CPV (used for collision detection & unmerge).
    pub fn build_file_owners(&self) -> FxHashMap<PathBuf, Vec<Cpv>> {
        let per_pkg: Vec<(Cpv, Vec<PathBuf>)> = self
            .packages
            .par_iter()
            .filter_map(|pkg| {
                let contents = pkg.read_contents().ok()?;
                let paths = contents
                    .into_iter()
                    .filter(|c| !matches!(c, ContentEntry::Dir { .. }))
                    .map(|c| c.path().to_path_buf())
                    .collect();
                Some((pkg.cpv.clone(), paths))
            })
            .collect();

        let mut map: FxHashMap<PathBuf, Vec<Cpv>> = FxHashMap::default();
        for (cpv, paths) in per_pkg {
            for p in paths {
                map.entry(p).or_default().push(cpv.clone());
            }
        }
        map
    }
}

fn read_vdb_entry(cpv: Cpv, vdb_dir: PathBuf) -> InstalledPkg {
    let read_opt = |name: &str| -> String {
        fs::read_to_string(vdb_dir.join(name))
            .map(|s| s.trim().to_owned())
            .unwrap_or_default()
    };

    let eapi = read_opt("EAPI").parse().unwrap_or(Eapi::Eapi8);
    let slot = read_opt("SLOT").parse().unwrap_or_default();
    let repository = CompactString::new(read_opt("repository"));
    let use_flags = read_opt("USE")
        .split_whitespace()
        .map(CompactString::new)
        .collect();
    let iuse = read_opt("IUSE")
        .split_whitespace()
        .map(CompactString::new)
        .collect();
    let counter = read_opt("COUNTER").parse().unwrap_or(0);
    let build_id = read_opt("BUILD_ID").parse().ok();
    let size = read_opt("SIZE").parse().unwrap_or(0);
    let build_time = read_opt("BUILD_TIME").parse().unwrap_or(0);
    let needed_elf2 = fs::read_to_string(vdb_dir.join("NEEDED.ELF.2"))
        .map(|s| {
            s.lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default();

    InstalledPkg {
        cpv,
        eapi,
        slot,
        repository,
        use_flags,
        iuse,
        rdepend: read_opt("RDEPEND"),
        pdepend: read_opt("PDEPEND"),
        bdepend: read_opt("BDEPEND"),
        idepend: read_opt("IDEPEND"),
        depend: read_opt("DEPEND"),
        description: read_opt("DESCRIPTION"),
        counter,
        build_id,
        size,
        build_time,
        needed_elf2,
        provides: read_opt("PROVIDES"),
        requires: read_opt("REQUIRES"),
        vdb_dir,
    }
}

/// Portage `/var/lib/portage/world` set file reader & atomic writer.
#[derive(Debug, Clone, Default)]
pub struct WorldFile {
    pub atoms: IndexSet<String>,
}

impl WorldFile {
    pub fn load(path: &Path) -> Result<Self, RepoError> {
        if !path.is_file() {
            return Ok(Self::default());
        }
        let raw = fs::read_to_string(path).map_err(|source| RepoError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        let atoms = raw
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .map(ToOwned::to_owned)
            .collect();
        Ok(Self { atoms })
    }

    pub fn add(&mut self, atom: impl Into<String>) -> bool {
        self.atoms.insert(atom.into())
    }

    pub fn remove(&mut self, atom: &str) -> bool {
        self.atoms.shift_remove(atom)
    }

    pub fn save(&self, path: &Path) -> Result<(), RepoError> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|source| RepoError::Io {
                path: parent.to_path_buf(),
                source,
            })?;
        }
        let mut sorted: Vec<&str> = self.atoms.iter().map(String::as_str).collect();
        sorted.sort_unstable();
        let mut out = String::new();
        for line in sorted {
            out.push_str(line);
            out.push('\n');
        }
        let tmp = path.with_extension("tmp");
        fs::write(&tmp, out).map_err(|source| RepoError::Io {
            path: tmp.clone(),
            source,
        })?;
        fs::rename(&tmp, path).map_err(|source| RepoError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        Ok(())
    }
}

/// Entry tracked for `@preserved-rebuild` when an upgraded library's SONAME is still required.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreservedLib {
    pub cpv: String,
    pub counter: u64,
    pub paths: Vec<PathBuf>,
}

/// Reads a simplified JSON or line-oriented `preserved_libs_registry` if present.
pub fn load_preserved_libs(path: &Path) -> Vec<PreservedLib> {
    let Ok(raw) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for line in raw.lines() {
        let line = line.trim();
        if line.is_empty()
            || line.starts_with('#')
            || line.starts_with('{')
            || line.starts_with('}')
        {
            continue;
        }
        // Lightweight tab-separated fallback format: `<cpv>\t<counter>\t<path1>:<path2>`
        let mut parts = line.split('\t');
        if let (Some(cpv), Some(cnt), Some(paths)) = (parts.next(), parts.next(), parts.next())
            && let Ok(counter) = cnt.parse::<u64>()
        {
            out.push(PreservedLib {
                cpv: cpv.to_owned(),
                counter,
                paths: paths.split(':').map(PathBuf::from).collect(),
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contents_roundtrip() {
        let samples = [
            "dir /usr/bin",
            "obj /usr/bin/my tool d41d8cd98f00b204e9800998ecf8427e 1700000000",
            "sym /usr/lib64/libfoo.so -> libfoo.so.1 1700000001",
        ];
        for s in samples {
            let parsed = ContentEntry::parse_line(s).unwrap();
            assert_eq!(parsed.to_string(), s);
        }
    }
}
