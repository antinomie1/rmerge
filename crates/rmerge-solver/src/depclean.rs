use std::collections::VecDeque;

use rmerge_config::PortageConfig;
use rmerge_pms::dep::{DepNode, flatten_active_items, parse_dep_expr};
use rmerge_pms::{Atom, Cpv};
use rmerge_repo::{InstalledPkg, Vdb, WorldFile};
use rustc_hash::{FxHashMap, FxHashSet};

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
    /// Installed packages safe to unmerge.
    pub removable: Vec<Cpv>,
    /// Targeted packages kept because another installed package or `@system` requires them.
    pub blocked: Vec<DepcleanBlocker>,
    pub protected_count: usize,
}

/// Computes packages removable by global `rmerge --depclean` via BFS from `@world` and `@system`.
pub fn compute_depclean(config: &PortageConfig, vdb: &Vdb, world: &WorldFile) -> DepcleanPlan {
    let mut seeds: Vec<Atom> = config.system_atoms().to_vec();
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
        // Match Portage `--depclean` default (`--with-bdeps=y`): preserve runtime and build deps.
        for dep_str in [
            &pkg.rdepend,
            &pkg.pdepend,
            &pkg.depend,
            &pkg.bdepend,
            &pkg.idepend,
        ] {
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

    let mut removable: Vec<Cpv> = vdb
        .packages
        .iter()
        .filter(|p| !reachable.contains(&p.cpv))
        .map(|p| p.cpv.clone())
        .collect();
    removable.sort();

    DepcleanPlan {
        protected_count: reachable.len(),
        removable,
        blocked: Vec::new(),
    }
}

/// Computes targeted `rmerge --depclean <atoms...>` matching Portage's exact behavior:
/// - Targeted packages MAY be in `@world` (they will be deselected from `world` if removable).
/// - A targeted package is protected if it belongs to `@system` or if any remaining
///   installed package requires it via active `RDEPEND`/`PDEPEND`/`DEPEND`/`BDEPEND`/`IDEPEND`.
/// - Runs to a fixed point so multi-package `rmerge -c A B` handles transitive protection cleanly.
pub fn compute_depclean_targets(
    config: &PortageConfig,
    vdb: &Vdb,
    targets: &[Atom],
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

    // 1. Protect `@system` packages from removal.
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
    for cpv in blockers.keys() {
        candidate_set.remove(cpv);
    }

    // 2. Pre-parse dependencies of all VDB packages once.
    let parsed_deps: Vec<(&InstalledPkg, Vec<DepNode<Atom>>)> = vdb
        .packages
        .iter()
        .map(|pkg| {
            let mut combined = Vec::new();
            for dep_str in [
                &pkg.rdepend,
                &pkg.pdepend,
                &pkg.depend,
                &pkg.bdepend,
                &pkg.idepend,
            ] {
                if !dep_str.is_empty()
                    && let Ok(ast) = parse_dep_expr(dep_str)
                {
                    combined.extend(ast);
                }
            }
            (pkg, combined)
        })
        .collect();

    // 3. Fixed-point reverse-dependency check: any non-removable VDB package needing a candidate
    //    blocks that candidate (and once kept, that candidate can in turn block its own deps).
    loop {
        let mut newly_blocked: FxHashMap<Cpv, Vec<(String, String)>> = FxHashMap::default();

        for (pkg, ast) in &parsed_deps {
            if candidate_set.contains(&pkg.cpv) {
                // Still slated for removal; does not block sibling removal targets.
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

    let mut removable: Vec<Cpv> = candidate_set.into_iter().collect();
    removable.sort();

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
