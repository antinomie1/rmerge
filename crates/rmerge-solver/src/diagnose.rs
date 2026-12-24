use std::collections::VecDeque;

use compact_str::CompactString;
use indexmap::IndexMap;
use rmerge_config::{EffectiveUse, PortageConfig};
use rmerge_pms::dep::{DepNode, eval_required_use, parse_dep_expr, parse_req_use};
use rmerge_pms::{Atom, Cpv, SlotDep, UseDepDefault, UseDepOp};
use rmerge_repo::{EbuildRecord, RepoIndex, Vdb};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::{SolveOptions, SuggestionKind, UnmaskSuggestion};

/// Actionable USE flag change required on a specific package to satisfy a dependent.
#[derive(Debug, Clone)]
pub struct UseChangeNeeded {
    pub cpv: Cpv,
    pub repo: CompactString,
    pub enable: Vec<CompactString>,
    pub disable: Vec<CompactString>,
    pub required_by: Vec<Cpv>,
}

/// Unmet `REQUIRED_USE` constraint on a package in the dependency graph.
#[derive(Debug, Clone)]
pub struct RequiredUseViolation {
    pub cpv: Cpv,
    pub repo: CompactString,
    pub expr: String,
    pub enabled_flags: Vec<CompactString>,
    pub required_by: Option<Cpv>,
}

/// Structured, human-readable dependency conflict report (Portage-grade diagnostics).
#[derive(Debug, Clone, Default)]
pub struct ConflictReport {
    pub use_changes: Vec<UseChangeNeeded>,
    pub required_use_violations: Vec<RequiredUseViolation>,
    pub unmask_suggestions: Vec<UnmaskSuggestion>,
    pub missing_deps: Vec<(Option<Cpv>, Atom)>,
    pub summary: String,
}

/// Performs a fast relaxed BFS across the target dependency graph when `PubGrub` reports
/// `NoSolution`, collecting every missing USE flag, `REQUIRED_USE` violation, masked dep,
/// and missing package so the user gets complete, actionable configuration fixes in one shot.
pub(crate) fn diagnose_conflict(
    targets: &[Atom],
    config: &PortageConfig,
    index: &RepoIndex,
    vdb: &Vdb,
    opts: &SolveOptions,
    fallback_summary: String,
) -> ConflictReport {
    let mut report = ConflictReport {
        summary: fallback_summary,
        ..ConflictReport::default()
    };

    // Map `(key, slot)` -> tentatively chosen record + working USE set (with suggested changes).
    let mut visited: FxHashSet<(CompactString, CompactString)> = FxHashSet::default();
    let mut queue: VecDeque<(&EbuildRecord, EffectiveUse, Option<Cpv>)> = VecDeque::new();
    let mut use_changes_map: IndexMap<Cpv, UseChangeNeeded> = IndexMap::new();
    let mut req_use_seen: FxHashSet<Cpv> = FxHashSet::default();
    let mut missing_seen: FxHashSet<String> = FxHashSet::default();
    let mut mask_seen: FxHashSet<Cpv> = FxHashSet::default();
    // Track extra USE flags requested by dependents so REQUIRED_USE is checked *after* USE fixes.
    let mut tentative_enable: FxHashMap<Cpv, FxHashSet<CompactString>> = FxHashMap::default();
    let mut tentative_disable: FxHashMap<Cpv, FxHashSet<CompactString>> = FxHashMap::default();
    let mut chosen_records: Vec<(&EbuildRecord, EffectiveUse, Option<Cpv>)> = Vec::new();

    // Seed BFS from user targets.
    for atom in targets {
        if atom.is_blocker() {
            continue;
        }
        if let Some((rec, eff)) = pick_best_relaxed(atom, config, index, vdb, opts) {
            let slot_key = (rec.cpv.key(), rec.meta.slot.slot.clone());
            if visited.insert(slot_key) {
                queue.push_back((rec, eff, None));
            }
        }
    }

    while let Some((rec, eff_use, parent_cpv)) = queue.pop_front() {
        chosen_records.push((rec, eff_use.clone(), parent_cpv));

        // Skip expanding unchanged installed packages unless deep/empty_tree.
        let is_installed = vdb
            .installed_for(&rec.cpv.key())
            .any(|p| p.cpv == rec.cpv && p.slot.slot == rec.meta.slot.slot);
        if is_installed && !opts.deep && !opts.empty_tree && chosen_records.len() > targets.len() {
            continue;
        }

        let dep_strings: &[&str] = if !is_installed || opts.with_bdeps || opts.empty_tree {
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
            let Ok(ast) = parse_dep_expr(raw) else {
                continue;
            };
            let mut active_atoms = Vec::new();
            collect_diagnostic_atoms(&ast, &eff_use, vdb, index, config, &mut active_atoms);

            for atom in active_atoms {
                if atom.is_blocker() {
                    continue;
                }
                if !opts.update && !opts.empty_tree && !vdb.find_matching(atom).is_empty() {
                    continue;
                }

                let Some((dep_rec, dep_eff)) = pick_best_relaxed(atom, config, index, vdb, opts)
                else {
                    // Distinguish missing vs masked/unkeyworded
                    let all_matching = index.find_matching(atom);
                    if all_matching.is_empty() {
                        if vdb.find_matching(atom).is_empty()
                            && missing_seen.insert(atom.to_string())
                        {
                            report
                                .missing_deps
                                .push((Some(rec.cpv.clone()), atom.clone()));
                        }
                    } else if let Some(first) = all_matching.first()
                        && mask_seen.insert(first.cpv.clone())
                    {
                        if config.is_masked(&first.cpv, &first.meta.slot, Some(&first.repo)) {
                            report.unmask_suggestions.push(UnmaskSuggestion {
                                kind: SuggestionKind::Mask,
                                cpv: first.cpv.clone(),
                                detail: format!("={}", first.cpv),
                            });
                        } else {
                            let kw = first
                                .meta
                                .keywords
                                .iter()
                                .find(|k| k.starts_with('~'))
                                .map_or("~amd64", CompactString::as_str);
                            report.unmask_suggestions.push(UnmaskSuggestion {
                                kind: SuggestionKind::Keyword,
                                cpv: first.cpv.clone(),
                                detail: format!("={} {kw}", first.cpv),
                            });
                        }
                    }
                    continue;
                };

                // Check USE-dep mismatches between `rec` -> `dep_rec`!
                for ud in &atom.use_deps {
                    let in_iuse = dep_rec
                        .meta
                        .iuse
                        .iter()
                        .any(|f| f.trim_start_matches(['+', '-']) == ud.flag.as_str());
                    let target_state = in_iuse.then(|| dep_eff.is_enabled(&ud.flag));
                    let parent_on = eff_use.is_enabled(&ud.flag);
                    if !ud.is_satisfied(target_state, parent_on) && in_iuse {
                        let need_enable =
                            matches!(ud.op, UseDepOp::Enabled | UseDepOp::Conditional)
                                || (matches!(ud.op, UseDepOp::Equal) && parent_on)
                                || (matches!(ud.op, UseDepOp::NotEqual) && !parent_on);

                        let entry =
                            use_changes_map
                                .entry(dep_rec.cpv.clone())
                                .or_insert_with(|| UseChangeNeeded {
                                    cpv: dep_rec.cpv.clone(),
                                    repo: dep_rec.repo.clone(),
                                    enable: Vec::new(),
                                    disable: Vec::new(),
                                    required_by: Vec::new(),
                                });
                        if need_enable {
                            if !entry.enable.contains(&ud.flag) {
                                entry.enable.push(ud.flag.clone());
                            }
                            tentative_enable
                                .entry(dep_rec.cpv.clone())
                                .or_default()
                                .insert(ud.flag.clone());
                        } else {
                            if !entry.disable.contains(&ud.flag) {
                                entry.disable.push(ud.flag.clone());
                            }
                            tentative_disable
                                .entry(dep_rec.cpv.clone())
                                .or_default()
                                .insert(ud.flag.clone());
                        }
                        if !entry.required_by.contains(&rec.cpv) {
                            entry.required_by.push(rec.cpv.clone());
                        }
                    } else if !ud.is_satisfied(target_state, parent_on)
                        && !in_iuse
                        && ud.default == Some(UseDepDefault::Disabled)
                    {
                        // Flag absent from target IUSE with (-) default; nothing toggleable.
                    }
                }

                let slot_key = (dep_rec.cpv.key(), dep_rec.meta.slot.slot.clone());
                if visited.insert(slot_key) {
                    queue.push_back((dep_rec, dep_eff, Some(rec.cpv.clone())));
                }
            }
        }
    }

    // Check REQUIRED_USE on every visited package AFTER applying tentative USE changes
    // (mirrors Portage: e.g. plasma-workspace with suggested `+X` satisfies `fontconfig? ( X )`,
    // while libcanberra still surfaces `udev? ( alsa )`).
    for (rec, mut eff_use, parent_cpv) in chosen_records {
        if rec.meta.required_use.is_empty() {
            continue;
        }
        if let Some(en) = tentative_enable.get(&rec.cpv) {
            for f in en {
                eff_use.enabled.insert(f.clone());
            }
        }
        if let Some(dis) = tentative_disable.get(&rec.cpv) {
            for f in dis {
                eff_use.enabled.remove(f.as_str());
            }
        }
        if let Ok(req_ast) = parse_req_use(&rec.meta.required_use)
            && !eval_required_use(&req_ast, |f| eff_use.is_enabled(f))
            && req_use_seen.insert(rec.cpv.clone())
        {
            let mut enabled_flags: Vec<CompactString> = rec
                .meta
                .iuse
                .iter()
                .map(|f| CompactString::new(f.trim_start_matches(['+', '-'])))
                .filter(|f| eff_use.is_enabled(f))
                .collect();
            enabled_flags.sort();
            enabled_flags.dedup();
            report.required_use_violations.push(RequiredUseViolation {
                cpv: rec.cpv.clone(),
                repo: rec.repo.clone(),
                expr: rec.meta.required_use.clone(),
                enabled_flags,
                required_by: parent_cpv,
            });
        }
    }

    report.use_changes = use_changes_map.into_values().collect();
    report
}

fn pick_best_relaxed<'a>(
    atom: &Atom,
    config: &PortageConfig,
    index: &'a RepoIndex,
    vdb: &Vdb,
    opts: &SolveOptions,
) -> Option<(&'a EbuildRecord, EffectiveUse)> {
    let key = atom.key();
    let explicit_slot = match &atom.slot {
        Some(SlotDep::Exact { slot, .. }) => Some(slot.as_str()),
        _ => None,
    };

    // If not updating, prefer already-installed version matching atom version+slot.
    if !opts.update && !opts.empty_tree {
        for inst in vdb.installed_for(&key) {
            if explicit_slot.is_some_and(|s| inst.slot.slot != s) {
                continue;
            }
            if atom.matches_pkg(&inst.cpv, &inst.slot, Some(&inst.repository))
                && let Some(rec) = index
                    .versions_for(&key)
                    .find(|r| r.cpv == inst.cpv && r.meta.slot.slot == inst.slot.slot)
            {
                let eff = config.effective_use(
                    &rec.cpv,
                    &rec.meta.slot,
                    Some(&rec.repo),
                    &rec.meta.iuse,
                    &rec.meta.keywords,
                );
                return Some((rec, eff));
            }
        }
    }

    // Otherwise pick newest unmasked & keyword-accepted candidate matching version+slot.
    for rec in index.versions_for(&key) {
        if explicit_slot.is_some_and(|s| rec.meta.slot.slot != s) {
            continue;
        }
        if !atom.matches_pkg(&rec.cpv, &rec.meta.slot, Some(&rec.repo)) {
            continue;
        }
        if config.is_masked(&rec.cpv, &rec.meta.slot, Some(&rec.repo))
            || !config.is_keyword_accepted(
                &rec.cpv,
                &rec.meta.slot,
                Some(&rec.repo),
                &rec.meta.keywords,
            )
        {
            continue;
        }
        let eff = config.effective_use(
            &rec.cpv,
            &rec.meta.slot,
            Some(&rec.repo),
            &rec.meta.iuse,
            &rec.meta.keywords,
        );
        return Some((rec, eff));
    }
    None
}

fn collect_diagnostic_atoms<'a>(
    nodes: &'a [DepNode<Atom>],
    parent_use: &EffectiveUse,
    vdb: &Vdb,
    index: &RepoIndex,
    config: &PortageConfig,
    out: &mut Vec<&'a Atom>,
) {
    for node in nodes {
        match node {
            DepNode::Item(a) => out.push(a),
            DepNode::AllOf(v) => collect_diagnostic_atoms(v, parent_use, vdb, index, config, out),
            DepNode::UseCond {
                flag,
                negated,
                children,
            } => {
                if parent_use.is_enabled(flag) != *negated {
                    collect_diagnostic_atoms(children, parent_use, vdb, index, config, out);
                }
            }
            DepNode::AnyOf(branches)
            | DepNode::ExactlyOne(branches)
            | DepNode::AtMostOne(branches) => {
                // Pick already-installed branch, or first unmasked branch
                let chosen = branches
                    .iter()
                    .find(|b| branch_has_installed(b, parent_use, vdb))
                    .or_else(|| {
                        branches
                            .iter()
                            .find(|b| branch_has_available(b, parent_use, index, config))
                    })
                    .or_else(|| branches.first());
                if let Some(c) = chosen {
                    collect_diagnostic_atoms(
                        std::slice::from_ref(c),
                        parent_use,
                        vdb,
                        index,
                        config,
                        out,
                    );
                }
            }
        }
    }
}

fn branch_has_installed(node: &DepNode<Atom>, parent_use: &EffectiveUse, vdb: &Vdb) -> bool {
    match node {
        DepNode::Item(a) => a.is_blocker() || !vdb.find_matching(a).is_empty(),
        DepNode::AllOf(v) => v.iter().all(|n| branch_has_installed(n, parent_use, vdb)),
        DepNode::AnyOf(v) | DepNode::ExactlyOne(v) | DepNode::AtMostOne(v) => {
            v.iter().any(|n| branch_has_installed(n, parent_use, vdb))
        }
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
                    .all(|n| branch_has_installed(n, parent_use, vdb))
            }
        }
    }
}

fn branch_has_available(
    node: &DepNode<Atom>,
    parent_use: &EffectiveUse,
    index: &RepoIndex,
    config: &PortageConfig,
) -> bool {
    match node {
        DepNode::Item(a) => {
            a.is_blocker()
                || index.find_matching(a).iter().any(|r| {
                    !config.is_masked(&r.cpv, &r.meta.slot, Some(&r.repo))
                        && config.is_keyword_accepted(
                            &r.cpv,
                            &r.meta.slot,
                            Some(&r.repo),
                            &r.meta.keywords,
                        )
                })
        }
        DepNode::AllOf(v) => v
            .iter()
            .all(|n| branch_has_available(n, parent_use, index, config)),
        DepNode::AnyOf(v) | DepNode::ExactlyOne(v) | DepNode::AtMostOne(v) => v
            .iter()
            .any(|n| branch_has_available(n, parent_use, index, config)),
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
                    .all(|n| branch_has_available(n, parent_use, index, config))
            }
        }
    }
}
