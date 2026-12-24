use std::cmp::Ordering;
use std::collections::VecDeque;

use compact_str::CompactString;
use indexmap::IndexMap;
use rmerge_config::PortageConfig;
use rmerge_pms::Atom;
use rmerge_pms::dep::{flatten_active_items, parse_dep_expr};
use rmerge_repo::Vdb;
use rustc_hash::{FxHashMap, FxHashSet};

use crate::provider::{GentooProvider, SolverPkg};
use crate::{ActionKind, MergePlan, PlannedAction, SolveOptions, use_flags_changed};

/// Transforms a solved `PubGrub` version assignment into a topologically ordered `MergePlan`.
pub(crate) fn build_merge_plan(
    solution: &IndexMap<SolverPkg, u32>,
    provider: &GentooProvider<'_>,
    targets: &[Atom],
    _config: &PortageConfig,
    vdb: &Vdb,
    opts: &SolveOptions,
) -> MergePlan {
    let target_keys: FxHashSet<CompactString> = targets.iter().map(Atom::key).collect();

    // 1. Collect all resolved records and determine which need action (merge/upgrade/reinstall).
    let mut selected_by_key: FxHashMap<CompactString, Vec<SolverPkg>> = FxHashMap::default();
    let mut actions_map: IndexMap<SolverPkg, PlannedAction> = IndexMap::new();

    for (pkg, ver_idx) in solution {
        let SolverPkg::Slot { key, slot } = pkg else {
            continue;
        };
        selected_by_key
            .entry(key.clone())
            .or_default()
            .push(pkg.clone());

        let Some((rec, eff_use)) = provider.get_record(pkg, *ver_idx) else {
            continue;
        };

        let same_slot_inst = vdb.installed_for(key).find(|inst| inst.slot.slot == *slot);
        let any_slot_inst = vdb.installed_for(key).next();
        let is_explicit_target = target_keys.contains(key);

        let (kind, replacing, old_use) = match same_slot_inst {
            None => {
                let k = if any_slot_inst.is_some() {
                    ActionKind::NewSlot
                } else {
                    ActionKind::New
                };
                (k, None, None)
            }
            Some(inst) => match rec.cpv.version.cmp(&inst.cpv.version) {
                Ordering::Greater => (
                    ActionKind::Upgrade,
                    Some(inst.cpv.clone()),
                    Some(inst.use_flags.clone()),
                ),
                Ordering::Less => (
                    ActionKind::Downgrade,
                    Some(inst.cpv.clone()),
                    Some(inst.use_flags.clone()),
                ),
                Ordering::Equal => {
                    let subslot_changed =
                        rec.meta.slot.effective_subslot() != inst.slot.effective_subslot();
                    let flags_changed = (opts.newuse || opts.changed_use)
                        && use_flags_changed(rec, &eff_use, inst, opts.newuse);
                    let forced =
                        opts.empty_tree || (is_explicit_target && !opts.update && !opts.onlydeps);
                    if subslot_changed || flags_changed || forced {
                        (
                            ActionKind::Reinstall,
                            Some(inst.cpv.clone()),
                            Some(inst.use_flags.clone()),
                        )
                    } else {
                        continue;
                    }
                }
            },
        };

        if opts.onlydeps && is_explicit_target {
            continue;
        }

        actions_map.insert(
            pkg.clone(),
            PlannedAction {
                cpv: rec.cpv.clone(),
                repo: rec.repo.clone(),
                slot: rec.meta.slot.clone(),
                kind,
                replacing,
                use_state: eff_use,
                iuse: rec.meta.iuse.clone(),
                old_use,
                is_binpkg: false,
                build_deps: Vec::new(),
            },
        );
    }

    // 2. Build dependency edges among planned actions (excluding PDEPEND to break cycles cleanly).
    let active_pkgs: Vec<SolverPkg> = actions_map.keys().cloned().collect();
    let mut in_degree: FxHashMap<SolverPkg, usize> =
        active_pkgs.iter().map(|p| (p.clone(), 0)).collect();
    let mut dependents: FxHashMap<SolverPkg, Vec<SolverPkg>> = FxHashMap::default();

    for pkg in &active_pkgs {
        let Some(&ver_idx) = solution.get(pkg) else {
            continue;
        };
        let Some((rec, eff_use)) = provider.get_record(pkg, ver_idx) else {
            continue;
        };

        for raw in [
            &rec.meta.bdepend,
            &rec.meta.depend,
            &rec.meta.idepend,
            &rec.meta.rdepend,
        ] {
            if let Ok(ast) = parse_dep_expr(raw) {
                let mut dep_atoms = Vec::new();
                flatten_active_items(&ast, |f| eff_use.is_enabled(f), &mut dep_atoms);
                let mut edges = Vec::new();
                for atom in dep_atoms.drain(..) {
                    if atom.is_blocker() {
                        continue;
                    }
                    if let Some(cands) = selected_by_key.get(&atom.key()) {
                        for dep_pkg in cands {
                            if dep_pkg != pkg && actions_map.contains_key(dep_pkg) {
                                edges.push(dep_pkg.clone());
                            }
                        }
                    }
                }
                edges.sort_by_key(ToString::to_string);
                edges.dedup();
                for dep_pkg in edges {
                    if let Some(dep_action) = actions_map.get(&dep_pkg) {
                        let dep_cpv = dep_action.cpv.clone();
                        if let Some(this_action) = actions_map.get_mut(pkg)
                            && !this_action.build_deps.contains(&dep_cpv)
                        {
                            this_action.build_deps.push(dep_cpv);
                            *in_degree.entry(pkg.clone()).or_insert(0) += 1;
                            dependents.entry(dep_pkg).or_default().push(pkg.clone());
                        }
                    }
                }
            }
        }
    }

    // 3. Kahn's topological sort; any remaining cycle members are appended deterministically.
    let mut ready: VecDeque<SolverPkg> = active_pkgs
        .iter()
        .filter(|p| in_degree.get(*p).copied().unwrap_or(0) == 0)
        .cloned()
        .collect();

    let mut ordered = Vec::with_capacity(active_pkgs.len());
    let mut emitted = FxHashSet::default();

    while let Some(pkg) = ready.pop_front() {
        if !emitted.insert(pkg.clone()) {
            continue;
        }
        ordered.push(pkg.clone());
        if let Some(nexts) = dependents.get(&pkg) {
            for next in nexts {
                if let Some(deg) = in_degree.get_mut(next) {
                    *deg = deg.saturating_sub(1);
                    if *deg == 0 {
                        ready.push_back(next.clone());
                    }
                }
            }
        }
    }

    // Break any residual RDEPEND cycle deterministically.
    for pkg in active_pkgs {
        if emitted.insert(pkg.clone()) {
            ordered.push(pkg);
        }
    }

    let mut blockers = provider.blockers.borrow().clone();
    blockers.sort_by_key(ToString::to_string);
    blockers.dedup();
    let mut plan = MergePlan {
        blockers,
        ..MergePlan::default()
    };

    for pkg in ordered {
        if let Some(action) = actions_map.shift_remove(&pkg) {
            match action.kind {
                ActionKind::New | ActionKind::NewSlot => plan.new_count += 1,
                ActionKind::Upgrade | ActionKind::Downgrade => plan.upgrade_count += 1,
                ActionKind::Reinstall => plan.reinstall_count += 1,
            }
            plan.actions.push(action);
        }
    }
    plan.total_packages = plan.actions.len();

    plan
}
