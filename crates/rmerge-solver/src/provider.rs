use std::cell::RefCell;
use std::cmp::Reverse;
use std::fmt;

use compact_str::CompactString;
use indexmap::IndexMap;
use pubgrub::{
    DefaultStringReporter, Dependencies, DependencyConstraints, DependencyProvider,
    PackageResolutionStatistics, PubGrubError, Ranges, Reporter, resolve,
};
use rmerge_config::{EffectiveUse, PortageConfig};
use rmerge_pms::dep::{DepNode, eval_required_use, parse_dep_expr, parse_req_use};
use rmerge_pms::{Atom, SlotDep};
use rmerge_repo::{EbuildRecord, RepoIndex, Vdb};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::{SolveOptions, SolverError, SuggestionKind, UnmaskSuggestion};

/// `PubGrub` package key partitioned by `(category/package, slot)` so multiple Gentoo slots
/// (e.g. `dev-lang/python:3.12` and `:3.13`) coexist cleanly in one resolution.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum SolverPkg {
    Root,
    Slot {
        key: CompactString,
        slot: CompactString,
    },
}

impl fmt::Display for SolverPkg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Root => f.write_str("@targets"),
            Self::Slot { key, slot } => {
                if slot == "0" {
                    f.write_str(key)
                } else {
                    write!(f, "{key}:{slot}")
                }
            }
        }
    }
}

/// Candidate version bundle for a `(key, slot)` pair, sorted ascending by PMS `Version`.
/// `PubGrub` works over dense `u32` indices into `candidates` for near-instant range math.
#[derive(Debug)]
pub(crate) struct SlotPool<'a> {
    pub candidates: Vec<&'a EbuildRecord>,
    pub effective_uses: Vec<EffectiveUse>,
    pub installed_idx: Option<u32>,
    /// True when the installed VDB version in this slot is strictly newer than all tree candidates.
    pub installed_newer_than_tree: bool,
}

/// High-speed `astral-pubgrub` dependency provider over Gentoo repositories and VDB.
pub(crate) struct GentooProvider<'a> {
    pub config: &'a PortageConfig,
    pub index: &'a RepoIndex,
    pub vdb: &'a Vdb,
    pub opts: &'a SolveOptions,
    targets: &'a [Atom],
    pools: RefCell<FxHashMap<SolverPkg, SlotPool<'a>>>,
    pub blockers: RefCell<Vec<Atom>>,
}

impl<'a> GentooProvider<'a> {
    pub fn new(
        targets: &'a [Atom],
        config: &'a PortageConfig,
        index: &'a RepoIndex,
        vdb: &'a Vdb,
        opts: &'a SolveOptions,
    ) -> Result<Self, SolverError> {
        let provider = Self {
            config,
            index,
            vdb,
            opts,
            targets,
            pools: RefCell::new(FxHashMap::default()),
            blockers: RefCell::new(Vec::new()),
        };

        // Pre-validate user targets early for clear diagnostics & unmask hints.
        for atom in targets {
            if atom.is_blocker() {
                continue;
            }
            let matching = index.find_matching(atom);
            if matching.is_empty() {
                // Allow installed VDB-only packages (e.g. old kernel slots or removed ebuilds).
                if !vdb.find_matching(atom).is_empty() {
                    continue;
                }
                return Err(SolverError::PackageNotFound(atom.to_string()));
            }
            let any_usable = matching.iter().any(|r| {
                if config.is_masked(&r.cpv, &r.meta.slot, Some(&r.repo))
                    || !config.is_keyword_accepted(
                        &r.cpv,
                        &r.meta.slot,
                        Some(&r.repo),
                        &r.meta.keywords,
                    )
                {
                    return false;
                }
                if r.meta.license.is_empty() || vdb.get_cpv(&r.cpv).is_some() {
                    return true;
                }
                let eff = config.effective_use(
                    &r.cpv,
                    &r.meta.slot,
                    Some(&r.repo),
                    &r.meta.iuse,
                    &r.meta.keywords,
                );
                config.is_license_accepted(
                    &r.cpv,
                    &r.meta.slot,
                    Some(&r.repo),
                    &r.meta.license,
                    &eff,
                )
            });
            if !any_usable {
                if !vdb.find_matching(atom).is_empty() && opts.update {
                    continue;
                }
                let suggestions = collect_unmask_suggestions(&matching, config);
                return Err(SolverError::AllMasked {
                    atom: atom.to_string(),
                    suggestions,
                });
            }
        }

        Ok(provider)
    }

    pub fn solve(&self) -> Result<IndexMap<SolverPkg, u32>, SolverError> {
        match resolve(self, SolverPkg::Root, 0u32) {
            Ok(selected) => {
                let mut map = IndexMap::new();
                for (pkg, ver) in selected {
                    if pkg != SolverPkg::Root {
                        map.insert(pkg, ver);
                    }
                }
                Ok(map)
            }
            Err(PubGrubError::NoSolution(tree)) => {
                let raw = DefaultStringReporter::report(&tree);
                let report = crate::diagnose::diagnose_conflict(
                    self.targets,
                    self.config,
                    self.index,
                    self.vdb,
                    self.opts,
                    raw,
                );
                Err(SolverError::Conflict(Box::new(report)))
            }
            Err(PubGrubError::ErrorRetrievingDependencies {
                package, source, ..
            }) => Err(SolverError::Internal(format!("{package}: {source}"))),
            Err(PubGrubError::ErrorChoosingVersion { package, source }) => {
                Err(SolverError::Internal(format!("{package}: {source}")))
            }
            Err(PubGrubError::ErrorInShouldCancel(err)) => {
                Err(SolverError::Internal(err.to_string()))
            }
        }
    }

    pub fn get_record(
        &self,
        pkg: &SolverPkg,
        idx: u32,
    ) -> Option<(&'a EbuildRecord, EffectiveUse)> {
        let pools = self.pools.borrow();
        let pool = pools.get(pkg)?;
        let i = idx as usize;
        Some((pool.candidates[i], pool.effective_uses[i].clone()))
    }

    /// Lazily constructs the sorted candidate pool for `(key, slot)`.
    fn ensure_pool(&self, pkg: &SolverPkg) {
        if self.pools.borrow().contains_key(pkg) {
            return;
        }
        let SolverPkg::Slot { key, slot } = pkg else {
            return;
        };

        let mut candidates: Vec<&'a EbuildRecord> = self
            .index
            .versions_for(key)
            .filter(|r| {
                if r.meta.slot.slot != *slot
                    || self.config.is_masked(&r.cpv, &r.meta.slot, Some(&r.repo))
                    || !self.config.is_keyword_accepted(
                        &r.cpv,
                        &r.meta.slot,
                        Some(&r.repo),
                        &r.meta.keywords,
                    )
                {
                    return false;
                }
                if r.meta.license.is_empty() || self.vdb.get_cpv(&r.cpv).is_some() {
                    return true;
                }
                let eff = self.config.effective_use(
                    &r.cpv,
                    &r.meta.slot,
                    Some(&r.repo),
                    &r.meta.iuse,
                    &r.meta.keywords,
                );
                self.config.is_license_accepted(
                    &r.cpv,
                    &r.meta.slot,
                    Some(&r.repo),
                    &r.meta.license,
                    &eff,
                )
            })
            .collect();

        // Deduplicate identical versions across repos (keep first by repo priority).
        let mut seen = FxHashSet::default();
        candidates.retain(|r| seen.insert(&r.cpv.version));
        // Ascending version order so higher u32 index == newer PMS version.
        candidates.sort_by(|a, b| a.cpv.version.cmp(&b.cpv.version));

        let effective_uses: Vec<EffectiveUse> = candidates
            .iter()
            .map(|r| {
                self.config.effective_use(
                    &r.cpv,
                    &r.meta.slot,
                    Some(&r.repo),
                    &r.meta.iuse,
                    &r.meta.keywords,
                )
            })
            .collect();

        let same_slot_inst = self
            .vdb
            .installed_for(key)
            .find(|inst| inst.slot.slot == *slot);

        let installed_idx = same_slot_inst.and_then(|inst| {
            candidates
                .iter()
                .position(|r| r.cpv.version == inst.cpv.version)
                .map(|p| p as u32)
        });

        let installed_newer_than_tree = same_slot_inst.is_some_and(|inst| {
            candidates
                .last()
                .is_some_and(|newest| inst.cpv.version > newest.cpv.version)
        });

        self.pools.borrow_mut().insert(
            pkg.clone(),
            SlotPool {
                candidates,
                effective_uses,
                installed_idx,
                installed_newer_than_tree,
            },
        );
    }

    /// Resolves an `Atom` to `(SolverPkg, Ranges<u32>)` in the dense index space.
    fn atom_to_constraint(
        &self,
        atom: &Atom,
        parent_use: Option<&EffectiveUse>,
    ) -> Option<(SolverPkg, Ranges<u32>)> {
        if atom.is_blocker() {
            if !self.vdb.find_matching(atom).is_empty() {
                self.blockers.borrow_mut().push(atom.clone());
            }
            return None;
        }

        let key = atom.key();
        let slot = self.pick_slot_for_atom(atom)?;
        let pkg = SolverPkg::Slot { key, slot };
        self.ensure_pool(&pkg);

        let pools = self.pools.borrow();
        let pool = pools.get(&pkg)?;
        if pool.candidates.is_empty() {
            return Some((pkg, Ranges::empty()));
        }

        let mut matching = Ranges::empty();
        for (i, rec) in pool.candidates.iter().enumerate() {
            if !atom.matches_pkg(&rec.cpv, &rec.meta.slot, Some(&rec.repo)) {
                continue;
            }
            if !atom_use_deps_match(atom, rec, &pool.effective_uses[i], parent_use, self.config) {
                continue;
            }
            matching = matching.union(&Ranges::singleton(i as u32));
        }

        Some((pkg, matching))
    }

    fn pick_slot_for_atom(&self, atom: &Atom) -> Option<CompactString> {
        if let Some(SlotDep::Exact { slot, .. }) = &atom.slot {
            return Some(slot.clone());
        }
        let key = atom.key();
        // Prefer an already-installed matching slot when not forcing an upgrade.
        if !self.opts.update {
            for inst in self.vdb.installed_for(&key) {
                if atom.matches_pkg(&inst.cpv, &inst.slot, Some(&inst.repository)) {
                    return Some(inst.slot.slot.clone());
                }
            }
        }
        // Otherwise pick the slot of the newest unmasked, keyword-accepted matching record.
        for rec in self.index.versions_for(&key) {
            if atom.matches_pkg(&rec.cpv, &rec.meta.slot, Some(&rec.repo))
                && !self
                    .config
                    .is_masked(&rec.cpv, &rec.meta.slot, Some(&rec.repo))
                && self.config.is_keyword_accepted(
                    &rec.cpv,
                    &rec.meta.slot,
                    Some(&rec.repo),
                    &rec.meta.keywords,
                )
            {
                return Some(rec.meta.slot.slot.clone());
            }
        }
        // Fallback: any existing slot so PubGrub reports a clean conflict.
        self.index
            .versions_for(&key)
            .next()
            .map(|r| r.meta.slot.slot.clone())
    }

    fn collect_dep_nodes(
        &self,
        nodes: &[DepNode<Atom>],
        parent_use: &EffectiveUse,
        constraints: &mut IndexMap<SolverPkg, Ranges<u32>>,
    ) {
        for node in nodes {
            match node {
                DepNode::Item(atom) => {
                    // Honor legacy profile `package.provided` (PMS Section 5.2.6).
                    if !atom.is_blocker()
                        && self
                            .config
                            .profile
                            .package_provided
                            .iter()
                            .any(|cpv| atom.matches_pkg(cpv, &rmerge_pms::Slot::default(), None))
                    {
                        continue;
                    }
                    // When not updating, an installed package that already satisfies a dependency
                    // atom (even if its exact version was removed from the ebuild tree) must not
                    // trigger an unsolicited upgrade.
                    if !self.opts.update
                        && !self.opts.empty_tree
                        && !atom.is_blocker()
                        && !self.vdb.find_matching(atom).is_empty()
                    {
                        continue;
                    }
                    if let Some((pkg, range)) = self.atom_to_constraint(atom, Some(parent_use)) {
                        if range.is_empty() && !self.vdb.find_matching(atom).is_empty() {
                            continue;
                        }
                        merge_constraint(constraints, pkg, range);
                    }
                }
                DepNode::AllOf(children) => {
                    self.collect_dep_nodes(children, parent_use, constraints);
                }
                DepNode::UseCond {
                    flag,
                    negated,
                    children,
                } => {
                    if parent_use.is_enabled(flag) != *negated {
                        self.collect_dep_nodes(children, parent_use, constraints);
                    }
                }
                DepNode::AnyOf(branches)
                | DepNode::ExactlyOne(branches)
                | DepNode::AtMostOne(branches) => {
                    if let Some(chosen) = self.pick_any_of_branch(branches, parent_use) {
                        self.collect_dep_nodes(
                            std::slice::from_ref(chosen),
                            parent_use,
                            constraints,
                        );
                    }
                }
            }
        }
    }

    /// Selects the best branch in a `|| ( ... )` group:
    /// 1. First branch already satisfied by VDB (minimizes unnecessary installs).
    /// 2. First branch satisfiable by available unmasked repository packages (PMS left-to-right).
    fn pick_any_of_branch<'b>(
        &self,
        branches: &'b [DepNode<Atom>],
        parent_use: &EffectiveUse,
    ) -> Option<&'b DepNode<Atom>> {
        // Pass 1: already installed in VDB
        for b in branches {
            if self.branch_installed(b, parent_use) {
                return Some(b);
            }
        }
        // Pass 2: satisfiable in RepoIndex
        for b in branches {
            if self.branch_satisfiable(b, parent_use) {
                return Some(b);
            }
        }
        branches.first()
    }

    fn branch_installed(&self, node: &DepNode<Atom>, parent_use: &EffectiveUse) -> bool {
        match node {
            DepNode::Item(atom) => {
                if atom.is_blocker() {
                    return true;
                }
                !self.vdb.find_matching(atom).is_empty()
            }
            DepNode::AllOf(v) => v.iter().all(|n| self.branch_installed(n, parent_use)),
            DepNode::AnyOf(v) => v.iter().any(|n| self.branch_installed(n, parent_use)),
            DepNode::UseCond {
                flag,
                negated,
                children,
            } => {
                if parent_use.is_enabled(flag) == *negated {
                    true
                } else {
                    children
                        .iter()
                        .all(|n| self.branch_installed(n, parent_use))
                }
            }
            DepNode::ExactlyOne(v) | DepNode::AtMostOne(v) => {
                v.iter().any(|n| self.branch_installed(n, parent_use))
            }
        }
    }

    fn branch_satisfiable(&self, node: &DepNode<Atom>, parent_use: &EffectiveUse) -> bool {
        match node {
            DepNode::Item(atom) => {
                if atom.is_blocker() {
                    return true;
                }
                self.atom_to_constraint(atom, Some(parent_use))
                    .is_some_and(|(_, r)| !r.is_empty())
            }
            DepNode::AllOf(v) => v.iter().all(|n| self.branch_satisfiable(n, parent_use)),
            DepNode::AnyOf(v) => v.iter().any(|n| self.branch_satisfiable(n, parent_use)),
            DepNode::UseCond {
                flag,
                negated,
                children,
            } => {
                if parent_use.is_enabled(flag) == *negated {
                    true
                } else {
                    children
                        .iter()
                        .all(|n| self.branch_satisfiable(n, parent_use))
                }
            }
            DepNode::ExactlyOne(v) | DepNode::AtMostOne(v) => {
                v.iter().any(|n| self.branch_satisfiable(n, parent_use))
            }
        }
    }
}

impl DependencyProvider for GentooProvider<'_> {
    type P = SolverPkg;
    type V = u32;
    type VS = Ranges<u32>;
    type M = String;
    type Err = SolverError;
    type Priority = (u32, Reverse<usize>);

    fn prioritize(
        &self,
        package: &Self::P,
        range: &Self::VS,
        stats: &PackageResolutionStatistics,
    ) -> Self::Priority {
        if *package == SolverPkg::Root {
            return (u32::MAX, Reverse(0));
        }
        self.ensure_pool(package);
        let pools = self.pools.borrow();
        let count = pools.get(package).map_or(0, |pool| {
            (0..pool.candidates.len() as u32)
                .filter(|v| range.contains(v))
                .count()
        });
        // Fewest matching candidates & highest conflict count first (standard PubGrub heuristic).
        (stats.conflict_count(), Reverse(count))
    }

    fn choose_version(
        &self,
        package: &Self::P,
        range: &Self::VS,
    ) -> Result<Option<Self::V>, Self::Err> {
        if *package == SolverPkg::Root {
            return Ok(range.contains(&0).then_some(0));
        }
        self.ensure_pool(package);
        let pools = self.pools.borrow();
        let Some(pool) = pools.get(package) else {
            return Ok(None);
        };

        // If `--update` is off and an already-installed version satisfies `range`, keep it.
        if !self.opts.update
            && !self.opts.empty_tree
            && let Some(inst_idx) = pool.installed_idx
            && range.contains(&inst_idx)
        {
            return Ok(Some(inst_idx));
        }

        // Otherwise choose the newest (highest index) matching version.
        for idx in (0..pool.candidates.len() as u32).rev() {
            if range.contains(&idx) {
                return Ok(Some(idx));
            }
        }
        Ok(None)
    }

    fn get_dependencies(
        &self,
        package: &Self::P,
        version: &Self::V,
    ) -> Result<Dependencies<Self::P, Self::VS, Self::M>, Self::Err> {
        let mut constraints: IndexMap<SolverPkg, Ranges<u32>> = IndexMap::new();

        if *package == SolverPkg::Root {
            for atom in self.targets {
                if let Some((pkg, range)) = self.atom_to_constraint(atom, None) {
                    if range.is_empty() && !self.vdb.find_matching(atom).is_empty() {
                        // Already satisfied by an installed VDB-only package; keep untouched.
                        continue;
                    }
                    merge_constraint(&mut constraints, pkg, range);
                } else if !atom.is_blocker() && self.vdb.find_matching(atom).is_empty() {
                    return Ok(Dependencies::Unavailable(format!(
                        "no matching candidate for {atom}"
                    )));
                }
            }
            return Ok(Dependencies::Available(constraints.into_iter().collect()));
        }

        if self.opts.nodeps {
            return Ok(Dependencies::Available(DependencyConstraints::default()));
        }

        self.ensure_pool(package);
        let (rec, eff_use, is_already_installed, skip_downgrade_deps) = {
            let pools = self.pools.borrow();
            let Some(pool) = pools.get(package) else {
                return Ok(Dependencies::Unavailable("package pool missing".to_owned()));
            };
            let idx = *version as usize;
            let Some(&rec) = pool.candidates.get(idx) else {
                return Ok(Dependencies::Unavailable(
                    "version index out of bounds".to_owned(),
                ));
            };
            (
                rec,
                pool.effective_uses[idx].clone(),
                pool.installed_idx == Some(*version),
                self.opts.update && pool.installed_newer_than_tree,
            )
        };

        // Do not expand dependencies of an older tree version when keeping a newer VDB package.
        if skip_downgrade_deps {
            return Ok(Dependencies::Available(DependencyConstraints::default()));
        }

        // Validate REQUIRED_USE on selected package version.
        if !rec.meta.required_use.is_empty()
            && let Ok(req_ast) = parse_req_use(&rec.meta.required_use)
            && !eval_required_use(&req_ast, |f| eff_use.is_enabled(f))
        {
            return Ok(Dependencies::Unavailable(format!(
                "REQUIRED_USE unsatisfied ({}) for {}",
                rec.meta.required_use, rec.cpv
            )));
        }

        // Shallow mode: skip traversing unchanged installed packages unless `--deep` or `--empty-tree`.
        if is_already_installed && !self.opts.deep && !self.opts.empty_tree {
            return Ok(Dependencies::Available(DependencyConstraints::default()));
        }

        // Expand RDEPEND + PDEPEND + (DEPEND/BDEPEND/IDEPEND when building or `--with-bdeps`).
        let include_build = !is_already_installed || self.opts.with_bdeps || self.opts.empty_tree;
        let dep_strings: &[&str] = if include_build {
            &[
                &rec.meta.rdepend,
                &rec.meta.pdepend,
                &rec.meta.depend,
                &rec.meta.bdepend,
                &rec.meta.idepend,
            ]
        } else {
            &[&rec.meta.rdepend, &rec.meta.pdepend]
        };

        for raw in dep_strings {
            if raw.is_empty() {
                continue;
            }
            if let Ok(ast) = parse_dep_expr(raw) {
                self.collect_dep_nodes(&ast, &eff_use, &mut constraints);
            }
        }

        Ok(Dependencies::Available(constraints.into_iter().collect()))
    }
}

fn merge_constraint(
    map: &mut IndexMap<SolverPkg, Ranges<u32>>,
    pkg: SolverPkg,
    range: Ranges<u32>,
) {
    if let Some(existing) = map.get_mut(&pkg) {
        *existing = existing.intersection(&range);
    } else {
        map.insert(pkg, range);
    }
}

fn atom_use_deps_match(
    atom: &Atom,
    target: &EbuildRecord,
    target_use: &EffectiveUse,
    parent_use: Option<&EffectiveUse>,
    config: &PortageConfig,
) -> bool {
    if atom.use_deps.is_empty() {
        return true;
    }
    for ud in &atom.use_deps {
        let in_iuse = target
            .meta
            .iuse
            .iter()
            .any(|f| f.trim_start_matches(['+', '-']) == ud.flag.as_str())
            || config.implicit_iuse.contains(ud.flag.as_str());
        let target_state = in_iuse.then(|| target_use.is_enabled(&ud.flag));
        let parent_enabled = parent_use.is_some_and(|pu| pu.is_enabled(&ud.flag));
        if !ud.is_satisfied(target_state, parent_enabled) {
            return false;
        }
    }
    true
}

fn collect_unmask_suggestions(
    records: &[&EbuildRecord],
    config: &PortageConfig,
) -> Vec<UnmaskSuggestion> {
    let mut out = Vec::new();
    for rec in records.iter().take(3) {
        if config.is_masked(&rec.cpv, &rec.meta.slot, Some(&rec.repo)) {
            out.push(UnmaskSuggestion {
                kind: SuggestionKind::Mask,
                cpv: rec.cpv.clone(),
                detail: format!("={}", rec.cpv),
            });
        } else if !config.is_keyword_accepted(
            &rec.cpv,
            &rec.meta.slot,
            Some(&rec.repo),
            &rec.meta.keywords,
        ) {
            let kw = rec
                .meta
                .keywords
                .iter()
                .find(|k| k.starts_with('~'))
                .map_or("~amd64", CompactString::as_str);
            out.push(UnmaskSuggestion {
                kind: SuggestionKind::Keyword,
                cpv: rec.cpv.clone(),
                detail: format!("={} {kw}", rec.cpv),
            });
        } else if !rec.meta.license.is_empty() {
            let eff = config.effective_use(
                &rec.cpv,
                &rec.meta.slot,
                Some(&rec.repo),
                &rec.meta.iuse,
                &rec.meta.keywords,
            );
            if !config.is_license_accepted(
                &rec.cpv,
                &rec.meta.slot,
                Some(&rec.repo),
                &rec.meta.license,
                &eff,
            ) {
                out.push(UnmaskSuggestion {
                    kind: SuggestionKind::License,
                    cpv: rec.cpv.clone(),
                    detail: format!("={} {}", rec.cpv, rec.meta.license),
                });
            }
        }
    }
    out
}
