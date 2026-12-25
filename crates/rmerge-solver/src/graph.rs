use std::cmp::Ordering;
use std::collections::VecDeque;

use compact_str::CompactString;
use indexmap::IndexMap;
use rmerge_config::PortageConfig;
use rmerge_pms::dep::{DepNode, flatten_active_items, parse_dep_expr};
use rmerge_pms::{Atom, Cpv, Slot, SlotDep};
use rmerge_repo::{BinHostIndex, InstalledPkg, Vdb};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::provider::{GentooProvider, SolverPkg};
use crate::{
    ActionKind, MergePlan, PlannedAction, SkippedConflict, SolveOptions, use_flags_changed,
};

/// Transforms a solved `PubGrub` version assignment into a topologically ordered `MergePlan`.
pub(crate) fn build_merge_plan(
    solution: &IndexMap<SolverPkg, u32>,
    provider: &GentooProvider<'_>,
    targets: &[Atom],
    config: &PortageConfig,
    vdb: &Vdb,
    opts: &SolveOptions,
) -> MergePlan {
    let target_keys: FxHashSet<CompactString> = targets.iter().map(Atom::key).collect();
    let allow_remote_binhost =
        opts.getbinpkg || opts.getbinpkgonly || config.has_feature("getbinpkg");
    let allow_local_binpkg = opts.usepkg || opts.usepkgonly || allow_remote_binhost;
    let local_only = (opts.usepkg || opts.usepkgonly) && !allow_remote_binhost;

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
                Ordering::Less => {
                    // Per Portage `--update`: never auto-downgrade an installed newer version
                    // unless an explicit versioned target atom demands it.
                    let explicit_version_pin =
                        targets.iter().any(|t| t.key() == *key && t.op.is_some());
                    if opts.update && !explicit_version_pin {
                        continue;
                    }
                    (
                        ActionKind::Downgrade,
                        Some(inst.cpv.clone()),
                        Some(inst.use_flags.clone()),
                    )
                }
                Ordering::Equal => {
                    let subslot_changed =
                        rec.meta.slot.effective_subslot() != inst.slot.effective_subslot();
                    let flags_changed = (opts.newuse || opts.changed_use)
                        && use_flags_changed(rec, &eff_use, inst, config, opts.newuse);
                    let forced = opts.empty_tree
                        || (is_explicit_target
                            && !opts.update
                            && !opts.onlydeps
                            && !opts.noreplace);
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
        if opts
            .exclude
            .iter()
            .any(|a| a.matches_pkg(&rec.cpv, &rec.meta.slot, Some(&rec.repo)))
        {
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
                binpkg_repo: None,
                build_deps: Vec::new(),
            },
        );
    }

    // 1a. PMS EAPI 5+ subslot rebuild (`:=`): when a planned upgrade changes a package's subslot,
    //     automatically schedule installed VDB dependents bound to the old subslot for rebuild.
    if !opts.nodeps && !opts.empty_tree {
        schedule_subslot_rebuilds(&mut actions_map, provider, config, vdb, opts);
    }

    // 1b. Portage-compatible conflict-skip: if an update or `--newuse` rebuild would violate
    //     an already-installed dependent's `RDEPEND` (which the currently installed package
    //     satisfies), skip the conflicting update/rebuild and report it cleanly.
    let skipped_conflicts = if !opts.empty_tree && (opts.update || opts.newuse || opts.changed_use)
    {
        prune_conflicting_rebuilds(&mut actions_map, solution, provider, vdb)
    } else {
        Vec::new()
    };

    // 1c. Tag surviving planned actions with matching local/remote binhost packages.
    if allow_local_binpkg && !actions_map.is_empty() {
        let needed_cpvs: FxHashSet<String> =
            actions_map.values().map(|a| a.cpv.to_string()).collect();
        let binhost = BinHostIndex::load_for_cpvs_with_mode(config, &needed_cpvs, !local_only);
        for action in actions_map.values_mut() {
            let cli_usepkg_excl = opts
                .usepkg_exclude
                .iter()
                .any(|a| a.matches_pkg(&action.cpv, &action.slot, Some(&action.repo)));
            let cli_getbinpkg_excl = opts
                .getbinpkg_exclude
                .iter()
                .any(|a| a.matches_pkg(&action.cpv, &action.slot, Some(&action.repo)));
            let excluded = if local_only {
                config.is_usepkg_excluded(&action.cpv, &action.slot, Some(&action.repo))
                    || cli_usepkg_excl
            } else {
                config.is_binpkg_excluded(&action.cpv, &action.slot, Some(&action.repo))
                    || cli_usepkg_excl
                    || cli_getbinpkg_excl
            };
            if !excluded
                && let Some(matched) = binhost
                    .find_all_matching_opts(
                        &action.cpv,
                        Some(&action.slot),
                        &action.use_state.enabled,
                        &action.iuse,
                        opts.binpkg_respect_use,
                        local_only,
                    )
                    .into_iter()
                    .next()
            {
                action.is_binpkg = true;
                action.binpkg_repo = Some(matched.binrepo.clone());
            }
        }
    }

    // 2. Build dependency edges among planned actions (excluding PDEPEND to break cycles cleanly).
    let active_pkgs: Vec<SolverPkg> = actions_map.keys().cloned().collect();
    let cpv_to_pkg: FxHashMap<Cpv, SolverPkg> = actions_map
        .iter()
        .map(|(pkg, act)| (act.cpv.clone(), pkg.clone()))
        .collect();
    let mut in_degree: FxHashMap<SolverPkg, usize> =
        active_pkgs.iter().map(|p| (p.clone(), 0)).collect();
    let mut dependents: FxHashMap<SolverPkg, Vec<SolverPkg>> = FxHashMap::default();

    // Seed DAG edges from any pre-populated `build_deps` (e.g. subslot `:=` rebuilds).
    for (pkg, act) in &actions_map {
        for dep_cpv in &act.build_deps {
            if let Some(dep_pkg) = cpv_to_pkg.get(dep_cpv)
                && dep_pkg != pkg
            {
                *in_degree.entry(pkg.clone()).or_insert(0) += 1;
                dependents
                    .entry(dep_pkg.clone())
                    .or_default()
                    .push(pkg.clone());
            }
        }
    }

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

    // Only surface blockers that match packages actually involved in planned actions.
    let action_keys: FxHashSet<CompactString> = actions_map.values().map(|a| a.cpv.key()).collect();
    let mut blockers: Vec<Atom> = provider
        .blockers
        .borrow()
        .iter()
        .filter(|b| action_keys.contains(&b.key()))
        .cloned()
        .collect();
    blockers.sort_by_key(ToString::to_string);
    blockers.dedup();
    let mut plan = MergePlan {
        blockers,
        skipped_conflicts,
        ..MergePlan::default()
    };

    for pkg in ordered {
        if let Some(action) = actions_map.shift_remove(&pkg) {
            match action.kind {
                ActionKind::New | ActionKind::NewSlot => plan.new_count += 1,
                ActionKind::Upgrade | ActionKind::Downgrade => plan.upgrade_count += 1,
                ActionKind::Reinstall => plan.reinstall_count += 1,
            }
            if action.is_binpkg {
                plan.binpkg_count += 1;
            }
            plan.actions.push(action);
        }
    }
    plan.total_packages = plan.actions.len();

    plan
}

struct PlannedRdep {
    pkg: SolverPkg,
    cpv: Cpv,
    use_flags: FxHashSet<CompactString>,
    ast: Vec<DepNode<Atom>>,
}

/// Checks every planned replacement against installed VDB `RDEPEND` constraints.
/// Runs to a fixed point so cascading conflicts (e.g. `opam` skipped -> `cmdliner` skipped)
/// are detected accurately just like Portage's backtracking skip logic.
fn prune_conflicting_rebuilds(
    actions_map: &mut IndexMap<SolverPkg, PlannedAction>,
    solution: &IndexMap<SolverPkg, u32>,
    provider: &GentooProvider<'_>,
    vdb: &Vdb,
) -> Vec<SkippedConflict> {
    // Fast pre-filter: only parse RDEPEND of VDB or planned packages that mention a planned key.
    let candidate_keys: Vec<CompactString> = actions_map
        .values()
        .filter(|a| a.replacing.is_some())
        .map(|a| a.cpv.key())
        .collect();
    if candidate_keys.is_empty() {
        return Vec::new();
    }

    let vdb_rdeps: Vec<(&InstalledPkg, Vec<DepNode<Atom>>)> = vdb
        .packages
        .iter()
        .filter(|p| {
            !p.rdepend.is_empty()
                && candidate_keys
                    .iter()
                    .any(|k| p.rdepend.contains(k.as_str()))
        })
        .filter_map(|p| Some((p, parse_dep_expr(&p.rdepend).ok()?)))
        .collect();

    let planned_rdeps: Vec<PlannedRdep> = actions_map
        .iter()
        .filter_map(|(dep_pkg, dep_action)| {
            let &ver_idx = solution.get(dep_pkg)?;
            let (rec, _) = provider.get_record(dep_pkg, ver_idx)?;
            if rec.meta.rdepend.is_empty()
                || !candidate_keys
                    .iter()
                    .any(|k| rec.meta.rdepend.contains(k.as_str()))
            {
                return None;
            }
            let ast = parse_dep_expr(&rec.meta.rdepend).ok()?;
            Some(PlannedRdep {
                pkg: dep_pkg.clone(),
                cpv: dep_action.cpv.clone(),
                use_flags: dep_action.use_state.enabled.clone(),
                ast,
            })
        })
        .collect();

    let mut skipped = Vec::new();

    loop {
        let mut to_remove: Vec<(SolverPkg, SkippedConflict)> = Vec::new();

        for (pkg, action) in actions_map.iter() {
            let Some(ref old_cpv) = action.replacing else {
                continue;
            };
            let Some(old_inst) = vdb.get_cpv(old_cpv) else {
                continue;
            };

            let target_key = action.cpv.key();
            let mut found_conflict: Option<SkippedConflict> = None;

            for &(dependent, ref dep_ast) in &vdb_rdeps {
                if dependent.cpv == old_inst.cpv || dependent.cpv == action.cpv {
                    continue;
                }
                // If `dependent` itself is being upgraded/rebuilt in `actions_map`, its fresh
                // ebuild RDEPEND (rather than stale VDB bound subslot) governs compatibility.
                let dep_slot_key = SolverPkg::Slot {
                    key: dependent.cpv.key(),
                    slot: dependent.slot.slot.clone(),
                };
                if actions_map.contains_key(&dep_slot_key) {
                    continue;
                }

                if let Some(broken_atom) = find_broken_rdep_atom(
                    dep_ast,
                    &dependent.use_flags,
                    &target_key,
                    old_inst,
                    &action.cpv,
                    &action.slot,
                    &action.repo,
                    &action.iuse,
                    &action.use_state.enabled,
                ) {
                    found_conflict = Some(SkippedConflict {
                        candidate: action.cpv.clone(),
                        installed: old_inst.cpv.clone(),
                        required_by: dependent.cpv.clone(),
                        atom: broken_atom,
                    });
                    break;
                }
            }

            if found_conflict.is_none() {
                for pr in &planned_rdeps {
                    if &pr.pkg == pkg || !actions_map.contains_key(&pr.pkg) {
                        continue;
                    }
                    if let Some(broken_atom) = find_broken_rdep_atom(
                        &pr.ast,
                        &pr.use_flags,
                        &target_key,
                        old_inst,
                        &action.cpv,
                        &action.slot,
                        &action.repo,
                        &action.iuse,
                        &action.use_state.enabled,
                    ) {
                        found_conflict = Some(SkippedConflict {
                            candidate: action.cpv.clone(),
                            installed: old_inst.cpv.clone(),
                            required_by: pr.cpv.clone(),
                            atom: broken_atom,
                        });
                        break;
                    }
                }
            }

            if let Some(conflict) = found_conflict {
                to_remove.push((pkg.clone(), conflict));
            }
        }

        if to_remove.is_empty() {
            break;
        }
        for (pkg, conflict) in to_remove {
            actions_map.shift_remove(&pkg);
            skipped.push(conflict);
        }
    }

    skipped
}

#[allow(clippy::too_many_arguments)]
fn find_broken_rdep_atom(
    nodes: &[DepNode<Atom>],
    dependent_use: &FxHashSet<CompactString>,
    target_key: &str,
    old_inst: &InstalledPkg,
    new_cpv: &Cpv,
    new_slot: &Slot,
    new_repo: &str,
    new_iuse: &[CompactString],
    new_enabled: &FxHashSet<CompactString>,
) -> Option<Atom> {
    for node in nodes {
        match node {
            DepNode::Item(atom) => {
                if atom.is_blocker() || atom.key() != target_key {
                    continue;
                }
                let old_ok = atom_matches_state(
                    atom,
                    &old_inst.cpv,
                    &old_inst.slot,
                    Some(&old_inst.repository),
                    &old_inst.iuse,
                    &old_inst.use_flags,
                    dependent_use,
                );
                if !old_ok {
                    continue;
                }
                let new_ok = atom_matches_state(
                    atom,
                    new_cpv,
                    new_slot,
                    Some(new_repo),
                    new_iuse,
                    new_enabled,
                    dependent_use,
                );
                if !new_ok {
                    return Some(atom.clone());
                }
            }
            DepNode::AllOf(children) => {
                if let Some(a) = find_broken_rdep_atom(
                    children,
                    dependent_use,
                    target_key,
                    old_inst,
                    new_cpv,
                    new_slot,
                    new_repo,
                    new_iuse,
                    new_enabled,
                ) {
                    return Some(a);
                }
            }
            DepNode::UseCond {
                flag,
                negated,
                children,
            } => {
                if dependent_use.contains(flag.as_str()) != *negated
                    && let Some(a) = find_broken_rdep_atom(
                        children,
                        dependent_use,
                        target_key,
                        old_inst,
                        new_cpv,
                        new_slot,
                        new_repo,
                        new_iuse,
                        new_enabled,
                    )
                {
                    return Some(a);
                }
            }
            // AnyOf (`||`) groups may be satisfied by sibling branches; do not falsely block.
            DepNode::AnyOf(_) | DepNode::ExactlyOne(_) | DepNode::AtMostOne(_) => {}
        }
    }
    None
}

fn atom_matches_state(
    atom: &Atom,
    cpv: &Cpv,
    slot: &Slot,
    repo: Option<&str>,
    iuse: &[CompactString],
    use_flags: &FxHashSet<CompactString>,
    parent_use: &FxHashSet<CompactString>,
) -> bool {
    if !atom.matches_pkg(cpv, slot, repo) {
        return false;
    }
    for ud in &atom.use_deps {
        let in_iuse = iuse
            .iter()
            .any(|f| f.trim_start_matches(['+', '-']) == ud.flag.as_str());
        let state = in_iuse.then(|| use_flags.contains(&ud.flag));
        let parent_on = parent_use.contains(&ud.flag);
        if !ud.is_satisfied(state, parent_on) {
            return false;
        }
    }
    true
}

/// Automatically schedules rebuilds for installed VDB packages whose bound `:slot/subslot=`
/// `RDEPEND` is invalidated by a planned subslot transition (PMS EAPI 5+ `:=` operator).
fn schedule_subslot_rebuilds(
    actions_map: &mut IndexMap<SolverPkg, PlannedAction>,
    provider: &GentooProvider<'_>,
    config: &PortageConfig,
    vdb: &Vdb,
    opts: &SolveOptions,
) {
    let subslot_changes: Vec<(CompactString, &InstalledPkg, Cpv, Slot, CompactString)> =
        actions_map
            .values()
            .filter_map(|action| {
                let old_cpv = action.replacing.as_ref()?;
                let old_inst = vdb.get_cpv(old_cpv)?;
                if old_inst.slot.effective_subslot() == action.slot.effective_subslot() {
                    return None;
                }
                Some((
                    action.cpv.key(),
                    old_inst,
                    action.cpv.clone(),
                    action.slot.clone(),
                    action.repo.clone(),
                ))
            })
            .collect();

    if subslot_changes.is_empty() {
        return;
    }

    let mut to_add: Vec<(SolverPkg, PlannedAction)> = Vec::new();
    for inst in &vdb.packages {
        if inst.rdepend.is_empty() || !inst.rdepend.contains('=') {
            continue;
        }
        let dep_pkg_key = SolverPkg::Slot {
            key: inst.cpv.key(),
            slot: inst.slot.slot.clone(),
        };
        if actions_map.contains_key(&dep_pkg_key) {
            continue;
        }

        let mut triggering_cpvs = Vec::new();
        for (lib_key, old_lib, new_lib_cpv, new_lib_slot, new_lib_repo) in &subslot_changes {
            if !inst.rdepend.contains(lib_key.as_str()) {
                continue;
            }
            if let Ok(ast) = parse_dep_expr(&inst.rdepend) {
                let mut active = Vec::new();
                flatten_active_items(&ast, |f| inst.use_flags.contains(f), &mut active);
                let broken_subslot = active.iter().any(|atom| {
                    !atom.is_blocker()
                        && atom.key() == *lib_key
                        && matches!(
                            atom.slot,
                            Some(SlotDep::Exact {
                                subslot: Some(_),
                                rebuild: true,
                                ..
                            })
                        )
                        && atom.matches_pkg(&old_lib.cpv, &old_lib.slot, Some(&old_lib.repository))
                        && !atom.matches_pkg(new_lib_cpv, new_lib_slot, Some(new_lib_repo))
                });
                if broken_subslot {
                    triggering_cpvs.push(new_lib_cpv.clone());
                }
            }
        }

        if triggering_cpvs.is_empty() {
            continue;
        }
        // Find the same installed version (or newest unmasked in same slot) in RepoIndex.
        let candidate = provider
            .index
            .versions_for(&inst.cpv.key())
            .find(|r| r.cpv == inst.cpv && r.meta.slot.slot == inst.slot.slot)
            .or_else(|| {
                provider.index.versions_for(&inst.cpv.key()).find(|r| {
                    r.meta.slot.slot == inst.slot.slot
                        && !config.is_masked(&r.cpv, &r.meta.slot, Some(&r.repo))
                        && config.is_keyword_accepted(
                            &r.cpv,
                            &r.meta.slot,
                            Some(&r.repo),
                            &r.meta.keywords,
                        )
                })
            });
        let Some(rec) = candidate else {
            continue;
        };
        if opts
            .exclude
            .iter()
            .any(|a| a.matches_pkg(&rec.cpv, &rec.meta.slot, Some(&rec.repo)))
        {
            continue;
        }
        let eff_use = config.effective_use(
            &rec.cpv,
            &rec.meta.slot,
            Some(&rec.repo),
            &rec.meta.iuse,
            &rec.meta.keywords,
        );
        let kind = match rec.cpv.version.cmp(&inst.cpv.version) {
            Ordering::Greater => ActionKind::Upgrade,
            Ordering::Less => ActionKind::Downgrade,
            Ordering::Equal => ActionKind::Reinstall,
        };
        to_add.push((
            dep_pkg_key,
            PlannedAction {
                cpv: rec.cpv.clone(),
                repo: rec.repo.clone(),
                slot: rec.meta.slot.clone(),
                kind,
                replacing: Some(inst.cpv.clone()),
                use_state: eff_use,
                iuse: rec.meta.iuse.clone(),
                old_use: Some(inst.use_flags.clone()),
                is_binpkg: false,
                binpkg_repo: None,
                build_deps: triggering_cpvs,
            },
        ));
    }

    for (k, act) in to_add {
        actions_map.entry(k).or_insert(act);
    }
}
