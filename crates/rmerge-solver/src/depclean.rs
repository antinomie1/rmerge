use std::collections::VecDeque;

use rmerge_config::PortageConfig;
use rmerge_pms::dep::{flatten_active_items, parse_dep_expr};
use rmerge_pms::{Atom, Cpv};
use rmerge_repo::{Vdb, WorldFile};
use rustc_hash::FxHashSet;

/// Result of `--depclean` reachability analysis over VDB.
#[derive(Debug, Clone, Default)]
pub struct DepcleanPlan {
    /// Installed packages unreachable from `@world` + `@system`, safe to unmerge.
    pub removable: Vec<Cpv>,
    pub protected_count: usize,
}

/// Computes packages removable by `rmerge --depclean` via BFS from `@world` and `@system`.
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
    }
}
