use std::collections::VecDeque;

use rmerge_config::PortageConfig;
use rmerge_pms::dep::{DepNode, flatten_active_items, parse_dep_expr};
use rmerge_pms::{Atom, Cpv};
use rmerge_repo::{InstalledPkg, Vdb, WorldFile};
use rustc_hash::{FxHashMap, FxHashSet};

/// Options controlling `--depclean` behavior (aligned with `emerge -c`).
#[derive(Debug, Clone)]
pub struct DepcleanOptions {
    /// Preserve build-time dependencies (`DEPEND`/`BDEPEND`/`IDEPEND`) as well as runtime deps.
    /// Defaults to `true` (matching Portage `--depclean` default `--with-bdeps=y`).
    pub with_bdeps: bool,
    /// Atoms excluded from removal (matching `emerge --depclean --exclude <atom>`).
    pub exclude: Vec<Atom>,
}

impl Default for DepcleanOptions {
    fn default() -> Self {
        Self {
            with_bdeps: true,
            exclude: Vec::new(),
        }
    }
}

/// Reason a targeted package cannot be removed by `rmerge --depclean <atom>`.
#[derive(Debug, Clone)]
pub struct DepcleanBlocker {
    pub target: Cpv,
    /// `(dependent_label, required_atom)` pairs (e.g. `("app-misc/jq-1.8.2", "dev-libs/oniguruma:0/5=")`
    /// or `("@system", "sys-apps/coreutils")`).
    pub needed_by: Vec<(String, String)>,
}

/// Result of `--depclean` reachability analysis over VDB.
#[derive(Debug, Clone, Default)]
pub struct DepcleanPlan {
    /// Installed packages safe to unmerge, ordered dependents-before-dependencies.
    pub removable: Vec<Cpv>,
    /// Targeted packages kept because another installed package or `@system` requires them.
    pub blocked: Vec<DepcleanBlocker>,
    pub protected_count: usize,
}

/// Computes packages removable by global `rmerge --depclean` via BFS from `@world` and `@system`.
pub fn compute_depclean(config: &PortageConfig, vdb: &Vdb, world: &WorldFile) -> DepcleanPlan {
    compute_depclean_with_opts(config, vdb, world, &DepcleanOptions::default())
}

/// Computes packages removable by global `rmerge --depclean` honoring `--with-bdeps` & `--exclude`.
pub fn compute_depclean_with_opts(
    config: &PortageConfig,
    vdb: &Vdb,
    world: &WorldFile,
    opts: &DepcleanOptions,
) -> DepcleanPlan {
    let mut seeds: Vec<Atom> = config.system_atoms().to_vec();
    seeds.extend(opts.exclude.iter().cloned());
    for line in &world.atoms {
        if let Ok(atom) = line.parse::<Atom>() {
            seeds.push(atom);
        }
    }

    let mut reachable: FxHashSet<Cpv> = FxHashSet::default();
    let mut queue: VecDeque<Cpv> = VecDeque::new();

    for atom in &seeds {
        for pkg in vdb.find_matching(atom) {
            if reachable.insert(pkg.cpv.clone()) {
                queue.push_back(pkg.cpv.clone());
            }
        }
    }

    while let Some(cpv) = queue.pop_front() {
        let Some(pkg) = vdb.get_cpv(&cpv) else {
            continue;
        };
        for dep_str in active_dep_strings(pkg, opts.with_bdeps) {
            if dep_str.is_empty() {
                continue;
            }
            let Ok(ast) = parse_dep_expr(dep_str) else {
                continue;
            };
            let mut atoms = Vec::new();
            flatten_active_items(&ast, |f| pkg.use_flags.contains(f), &mut atoms);
            for atom in atoms {
                if atom.is_blocker() {
                    continue;
                }
                for dep_pkg in vdb.find_matching(atom) {
                    if reachable.insert(dep_pkg.cpv.clone()) {
                        queue.push_back(dep_pkg.cpv.clone());
                    }
                }
            }
        }
    }

    let removable_set: FxHashSet<Cpv> = vdb
        .packages
        .iter()
        .filter(|p| !reachable.contains(&p.cpv))
        .map(|p| p.cpv.clone())
        .collect();
    let removable = order_for_safe_removal(&removable_set, vdb, opts.with_bdeps);

    DepcleanPlan {
        protected_count: reachable.len(),
        removable,
        blocked: Vec::new(),
    }
}

/// Computes targeted `rmerge --depclean <atoms...>` with default options.
pub fn compute_depclean_targets(
    config: &PortageConfig,
    vdb: &Vdb,
    targets: &[Atom],
) -> DepcleanPlan {
    compute_depclean_targets_with_opts(
        config,
        vdb,
        &WorldFile::default(),
        targets,
        &DepcleanOptions::default(),
    )
}

/// Computes targeted `rmerge --depclean <atoms...>`:
/// 1. Protects `@system`, `--exclude`, and any target required by another kept VDB package.
/// 2. Cascades to also clean strictly exclusive dependencies of the removed targets that are
///    neither in `@world`/`@system`/`--exclude` nor required by any remaining installed package.
/// 3. Orders removals dependents-first so libraries are unmerged after their consumers.
pub fn compute_depclean_targets_with_opts(
    config: &PortageConfig,
    vdb: &Vdb,
    world: &WorldFile,
    targets: &[Atom],
    opts: &DepcleanOptions,
) -> DepcleanPlan {
    let mut candidate_set: FxHashSet<Cpv> = FxHashSet::default();
    for atom in targets {
        for pkg in vdb.find_matching(atom) {
            candidate_set.insert(pkg.cpv.clone());
        }
    }
    if candidate_set.is_empty() {
        return DepcleanPlan {
            removable: Vec::new(),
            blocked: Vec::new(),
            protected_count: vdb.len(),
        };
    }

    let mut blockers: FxHashMap<Cpv, Vec<(String, String)>> = FxHashMap::default();

    // 1. Protect `@system` and `--exclude` packages from removal.
    for sys_atom in config.system_atoms() {
        for pkg in vdb.find_matching(sys_atom) {
            if candidate_set.contains(&pkg.cpv) {
                blockers
                    .entry(pkg.cpv.clone())
                    .or_default()
                    .push(("@system".to_owned(), sys_atom.to_string()));
            }
        }
    }
    for ex_atom in &opts.exclude {
        for pkg in vdb.find_matching(ex_atom) {
            if candidate_set.contains(&pkg.cpv) {
                blockers
                    .entry(pkg.cpv.clone())
                    .or_default()
                    .push(("--exclude".to_owned(), ex_atom.to_string()));
            }
        }
    }
    for cpv in blockers.keys() {
        candidate_set.remove(cpv);
    }

    // 2. Pre-parse dependencies of all VDB packages once.
    let parsed_deps: Vec<(&InstalledPkg, Vec<DepNode<Atom>>)> = vdb
        .packages
        .iter()
        .map(|pkg| {
            let mut combined = Vec::new();
            for dep_str in active_dep_strings(pkg, opts.with_bdeps) {
                if !dep_str.is_empty()
                    && let Ok(ast) = parse_dep_expr(dep_str)
                {
                    combined.extend(ast);
                }
            }
            (pkg, combined)
        })
        .collect();

    // 3. Fixed-point reverse-dependency check on explicit targets.
    loop {
        let mut newly_blocked: FxHashMap<Cpv, Vec<(String, String)>> = FxHashMap::default();

        for (pkg, ast) in &parsed_deps {
            if candidate_set.contains(&pkg.cpv) {
                continue;
            }
            collect_blocking_atoms(ast, pkg, vdb, &candidate_set, &mut newly_blocked);
        }

        if newly_blocked.is_empty() {
            break;
        }
        for (cpv, reasons) in newly_blocked {
            candidate_set.remove(&cpv);
            let entry = blockers.entry(cpv).or_default();
            for r in reasons {
                if !entry.contains(&r) {
                    entry.push(r);
                }
            }
        }
    }

    // 4. Cascade: collect transitive dependencies of unblocked targets that are NOT protected
    //    by `@world`, `@system`, or `--exclude`, then prune any still needed by kept packages.
    if !candidate_set.is_empty() {
        let mut protected_roots: FxHashSet<Cpv> = FxHashSet::default();
        for atom in config.system_atoms().iter().chain(&opts.exclude) {
            for pkg in vdb.find_matching(atom) {
                protected_roots.insert(pkg.cpv.clone());
            }
        }
        for line in &world.atoms {
            if let Ok(atom) = line.parse::<Atom>() {
                for pkg in vdb.find_matching(&atom) {
                    if !candidate_set.contains(&pkg.cpv) {
                        protected_roots.insert(pkg.cpv.clone());
                    }
                }
            }
        }

        let explicit_removable = candidate_set.clone();
        let mut cascade_queue: VecDeque<Cpv> = explicit_removable.iter().cloned().collect();
        while let Some(cpv) = cascade_queue.pop_front() {
            let Some(pkg) = vdb.get_cpv(&cpv) else {
                continue;
            };
            for dep_str in active_dep_strings(pkg, opts.with_bdeps) {
                if dep_str.is_empty() {
                    continue;
                }
                let Ok(ast) = parse_dep_expr(dep_str) else {
                    continue;
                };
                let mut atoms = Vec::new();
                flatten_active_items(&ast, |f| pkg.use_flags.contains(f), &mut atoms);
                for atom in atoms {
                    if atom.is_blocker() {
                        continue;
                    }
                    for dep_pkg in vdb.find_matching(atom) {
                        if !protected_roots.contains(&dep_pkg.cpv)
                            && candidate_set.insert(dep_pkg.cpv.clone())
                        {
                            cascade_queue.push_back(dep_pkg.cpv.clone());
                        }
                    }
                }
            }
        }

        // Fixed-point prune any cascade dep still needed by any kept VDB package.
        loop {
            let mut still_needed: FxHashMap<Cpv, Vec<(String, String)>> = FxHashMap::default();
            for (pkg, ast) in &parsed_deps {
                if candidate_set.contains(&pkg.cpv) {
                    continue;
                }
                collect_blocking_atoms(ast, pkg, vdb, &candidate_set, &mut still_needed);
            }
            let mut pruned = false;
            for cpv in still_needed.into_keys() {
                if !explicit_removable.contains(&cpv) && candidate_set.remove(&cpv) {
                    pruned = true;
                }
            }
            if !pruned {
                break;
            }
        }
    }

    let removable = order_for_safe_removal(&candidate_set, vdb, opts.with_bdeps);

    let mut blocked: Vec<DepcleanBlocker> = blockers
        .into_iter()
        .map(|(target, mut needed_by)| {
            needed_by.sort();
            needed_by.dedup();
            DepcleanBlocker { target, needed_by }
        })
        .collect();
    blocked.sort_by(|a, b| a.target.cmp(&b.target));

    DepcleanPlan {
        protected_count: vdb.len().saturating_sub(removable.len()),
        removable,
        blocked,
    }
}

fn active_dep_strings(pkg: &InstalledPkg, with_bdeps: bool) -> Vec<&str> {
    if with_bdeps {
        vec![
            &pkg.rdepend,
            &pkg.pdepend,
            &pkg.depend,
            &pkg.bdepend,
            &pkg.idepend,
        ]
    } else {
        vec![&pkg.rdepend, &pkg.pdepend]
    }
}

/// Orders `removable_set` so dependents are unmerged BEFORE the libraries/deps they require
/// (prevents `preserve-libs` from falsely keeping shared libraries of co-removed packages).
fn order_for_safe_removal(removable_set: &FxHashSet<Cpv>, vdb: &Vdb, with_bdeps: bool) -> Vec<Cpv> {
    let mut nodes: Vec<Cpv> = removable_set.iter().cloned().collect();
    nodes.sort();
    let mut in_deg: FxHashMap<Cpv, usize> = nodes.iter().map(|c| (c.clone(), 0)).collect();
    // Edge `dependent -> dependency` means `dependent` must be unmerged before `dependency`.
    let mut after: FxHashMap<Cpv, Vec<Cpv>> = FxHashMap::default();

    for cpv in &nodes {
        let Some(pkg) = vdb.get_cpv(cpv) else {
            continue;
        };
        let mut deps_seen: FxHashSet<Cpv> = FxHashSet::default();
        for dep_str in active_dep_strings(pkg, with_bdeps) {
            if dep_str.is_empty() {
                continue;
            }
            let Ok(ast) = parse_dep_expr(dep_str) else {
                continue;
            };
            let mut atoms = Vec::new();
            flatten_active_items(&ast, |f| pkg.use_flags.contains(f), &mut atoms);
            for atom in atoms {
                if atom.is_blocker() {
                    continue;
                }
                for dep_pkg in vdb.find_matching(atom) {
                    if dep_pkg.cpv != *cpv
                        && removable_set.contains(&dep_pkg.cpv)
                        && deps_seen.insert(dep_pkg.cpv.clone())
                    {
                        after
                            .entry(cpv.clone())
                            .or_default()
                            .push(dep_pkg.cpv.clone());
                        *in_deg.entry(dep_pkg.cpv.clone()).or_insert(0) += 1;
                    }
                }
            }
        }
    }

    let mut ready: VecDeque<Cpv> = nodes
        .iter()
        .filter(|c| in_deg.get(*c).copied().unwrap_or(0) == 0)
        .cloned()
        .collect();
    let mut ordered = Vec::with_capacity(nodes.len());
    let mut emitted = FxHashSet::default();

    while let Some(cpv) = ready.pop_front() {
        if !emitted.insert(cpv.clone()) {
            continue;
        }
        ordered.push(cpv.clone());
        if let Some(deps) = after.get(&cpv) {
            for d in deps {
                if let Some(deg) = in_deg.get_mut(d) {
                    *deg = deg.saturating_sub(1);
                    if *deg == 0 {
                        ready.push_back(d.clone());
                    }
                }
            }
        }
    }

    for cpv in nodes {
        if emitted.insert(cpv.clone()) {
            ordered.push(cpv);
        }
    }
    ordered
}

/// Evaluates `nodes` for kept package `owner` and records any target in `candidate_set`
/// that is solely satisfying a required dependency atom (including `|| ( ... )` groups).
fn collect_blocking_atoms(
    nodes: &[DepNode<Atom>],
    owner: &InstalledPkg,
    vdb: &Vdb,
    candidate_set: &FxHashSet<Cpv>,
    out: &mut FxHashMap<Cpv, Vec<(String, String)>>,
) {
    for node in nodes {
        match node {
            DepNode::Item(atom) => {
                if atom.is_blocker() {
                    continue;
                }
                let matches = vdb.find_matching(atom);
                // If another kept package already satisfies this atom, removing candidates is safe.
                let satisfied_by_kept = matches.iter().any(|p| !candidate_set.contains(&p.cpv));
                if satisfied_by_kept {
                    continue;
                }
                for m in matches {
                    if candidate_set.contains(&m.cpv) {
                        out.entry(m.cpv.clone())
                            .or_default()
                            .push((owner.cpv.to_string(), atom.to_string()));
                    }
                }
            }
            DepNode::AllOf(children) => {
                collect_blocking_atoms(children, owner, vdb, candidate_set, out);
            }
            DepNode::UseCond {
                flag,
                negated,
                children,
            } => {
                let active = owner.use_flags.contains(flag.as_str()) != *negated;
                if active {
                    collect_blocking_atoms(children, owner, vdb, candidate_set, out);
                }
            }
            DepNode::AnyOf(branches) | DepNode::ExactlyOne(branches) => {
                // If any branch is fully satisfied without using `candidate_set`, this group is safe.
                if branches
                    .iter()
                    .any(|b| node_satisfied_without(b, owner, vdb, candidate_set))
                {
                    continue;
                }
                // Otherwise, whichever branch is currently installed using a candidate must be kept.
                for b in branches {
                    if node_satisfied_without(b, owner, vdb, &FxHashSet::default()) {
                        collect_blocking_atoms(
                            std::slice::from_ref(b),
                            owner,
                            vdb,
                            candidate_set,
                            out,
                        );
                        break;
                    }
                }
            }
            DepNode::AtMostOne(_) => {}
        }
    }
}

fn node_satisfied_without(
    node: &DepNode<Atom>,
    owner: &InstalledPkg,
    vdb: &Vdb,
    excluded: &FxHashSet<Cpv>,
) -> bool {
    match node {
        DepNode::Item(atom) => {
            if atom.is_blocker() {
                return true;
            }
            vdb.find_matching(atom)
                .into_iter()
                .any(|p| !excluded.contains(&p.cpv))
        }
        DepNode::AllOf(children) => children
            .iter()
            .all(|c| node_satisfied_without(c, owner, vdb, excluded)),
        DepNode::UseCond {
            flag,
            negated,
            children,
        } => {
            let active = owner.use_flags.contains(flag.as_str()) != *negated;
            !active
                || children
                    .iter()
                    .all(|c| node_satisfied_without(c, owner, vdb, excluded))
        }
        DepNode::AnyOf(branches) | DepNode::ExactlyOne(branches) => branches
            .iter()
            .any(|b| node_satisfied_without(b, owner, vdb, excluded)),
        DepNode::AtMostOne(_) => true,
    }
}
