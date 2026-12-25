#![doc = "High-speed Gentoo dependency solver powered by `astral-pubgrub`."]

pub mod depclean;
pub mod diagnose;
pub mod graph;
pub mod provider;

use std::fmt;

use compact_str::CompactString;
use rmerge_config::{EffectiveUse, PortageConfig};
use rmerge_pms::{Atom, Cpv, Slot};
use rmerge_repo::{EbuildRecord, InstalledPkg, RepoIndex, Vdb};
use rustc_hash::FxHashSet;
use thiserror::Error;

pub use depclean::{
    DepcleanBlocker, DepcleanOptions, DepcleanPlan, compute_depclean, compute_depclean_targets,
    compute_depclean_targets_with_opts, compute_depclean_with_opts,
};
pub use diagnose::{ConflictReport, RequiredUseViolation, UseChangeNeeded};

#[derive(Debug, Error)]
pub enum SolverError {
    #[error("package not found: {0}")]
    PackageNotFound(String),
    #[error("ambiguous short package name '{name}'; matches: {matches}")]
    AmbiguousPackage { name: String, matches: String },
    #[error("all matching versions of {atom} are masked or missing keywords")]
    AllMasked {
        atom: String,
        suggestions: Vec<UnmaskSuggestion>,
    },
    #[error("dependency conflict")]
    Conflict(Box<ConflictReport>),
    #[error("REQUIRED_USE unsatisfied for {cpv}: {expr}")]
    RequiredUseUnsatisfied { cpv: String, expr: String },
    #[error("no matching binary packages found for --usepkgonly/--getbinpkgonly: {}", missing.iter().map(ToString::to_string).collect::<Vec<_>>().join(", "))]
    MissingBinpkg { missing: Vec<Cpv> },
    #[error("internal solver error: {0}")]
    Internal(String),
}

/// Suggested configuration change when a package is blocked by keywords/mask/USE.
#[derive(Debug, Clone)]
pub struct UnmaskSuggestion {
    pub kind: SuggestionKind,
    pub cpv: Cpv,
    pub detail: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SuggestionKind {
    Keyword,
    Mask,
    License,
    UseFlag,
}

/// Options controlling dependency resolution behavior (aligned with `emerge` flags).
#[derive(Debug, Clone)]
pub struct SolveOptions {
    pub update: bool,
    pub deep: bool,
    pub newuse: bool,
    pub changed_use: bool,
    pub with_bdeps: bool,
    pub empty_tree: bool,
    pub nodeps: bool,
    pub onlydeps: bool,
    pub noreplace: bool,
    pub usepkg: bool,
    pub usepkgonly: bool,
    pub getbinpkg: bool,
    pub getbinpkgonly: bool,
    pub binpkg_respect_use: bool,
    pub exclude: Vec<Atom>,
    pub usepkg_exclude: Vec<Atom>,
    pub getbinpkg_exclude: Vec<Atom>,
}

impl Default for SolveOptions {
    fn default() -> Self {
        Self {
            update: false,
            deep: false,
            newuse: false,
            changed_use: false,
            with_bdeps: false,
            empty_tree: false,
            nodeps: false,
            onlydeps: false,
            noreplace: false,
            usepkg: false,
            usepkgonly: false,
            getbinpkg: false,
            getbinpkgonly: false,
            binpkg_respect_use: true,
            exclude: Vec::new(),
            usepkg_exclude: Vec::new(),
            getbinpkg_exclude: Vec::new(),
        }
    }
}

/// Classification of a planned merge operation (mirrors Portage `[ebuild  N/U/R/NS ]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionKind {
    New,
    NewSlot,
    Upgrade,
    Downgrade,
    Reinstall,
}

impl ActionKind {
    pub const fn code(self) -> &'static str {
        match self {
            Self::New => "N",
            Self::NewSlot => "NS",
            Self::Upgrade => "U",
            Self::Downgrade => "UD",
            Self::Reinstall => "R",
        }
    }
}

/// Single package step in the topologically ordered merge plan.
#[derive(Debug, Clone)]
pub struct PlannedAction {
    pub cpv: Cpv,
    pub repo: CompactString,
    pub slot: Slot,
    pub kind: ActionKind,
    pub replacing: Option<Cpv>,
    pub use_state: EffectiveUse,
    pub iuse: Vec<CompactString>,
    pub old_use: Option<FxHashSet<CompactString>>,
    pub is_binpkg: bool,
    pub binpkg_repo: Option<CompactString>,
    pub build_deps: Vec<Cpv>,
}

/// Update or rebuild skipped because it would violate an installed dependent's constraint.
#[derive(Debug, Clone)]
pub struct SkippedConflict {
    pub candidate: Cpv,
    pub installed: Cpv,
    pub required_by: Cpv,
    pub atom: Atom,
}

/// Complete resolved installation plan.
#[derive(Debug, Clone, Default)]
pub struct MergePlan {
    pub actions: Vec<PlannedAction>,
    pub blockers: Vec<Atom>,
    pub skipped_conflicts: Vec<SkippedConflict>,
    pub total_packages: usize,
    pub new_count: usize,
    pub upgrade_count: usize,
    pub reinstall_count: usize,
    pub binpkg_count: usize,
}

impl fmt::Display for ActionKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code())
    }
}

/// Resolves a list of target atoms against `index`, `vdb`, and `config` using `astral-pubgrub`.
pub fn resolve(
    targets: &[Atom],
    config: &PortageConfig,
    index: &RepoIndex,
    vdb: &Vdb,
    opts: &SolveOptions,
) -> Result<MergePlan, SolverError> {
    if targets.is_empty() {
        return Ok(MergePlan::default());
    }

    let provider = provider::GentooProvider::new(targets, config, index, vdb, opts)?;
    let solution = provider.solve()?;
    let plan = graph::build_merge_plan(&solution, &provider, targets, config, vdb, opts);
    if opts.usepkgonly || opts.getbinpkgonly {
        let missing: Vec<Cpv> = plan
            .actions
            .iter()
            .filter(|a| !a.is_binpkg)
            .map(|a| a.cpv.clone())
            .collect();
        if !missing.is_empty() {
            return Err(SolverError::MissingBinpkg { missing });
        }
    }
    Ok(plan)
}

/// Resolves a user CLI target string (full atom, `cat/pkg`, or bare `pkg` name) into an `Atom`.
pub fn parse_user_target(input: &str, index: &RepoIndex) -> Result<Atom, SolverError> {
    if input.contains('/') {
        return input
            .parse::<Atom>()
            .map_err(|_| SolverError::PackageNotFound(input.to_owned()));
    }
    let matches = index.resolve_short_name(input);
    match matches {
        [] => Err(SolverError::PackageNotFound(input.to_owned())),
        [only] => only
            .parse::<Atom>()
            .map_err(|_| SolverError::PackageNotFound(input.to_owned())),
        many => Err(SolverError::AmbiguousPackage {
            name: input.to_owned(),
            matches: many
                .iter()
                .map(CompactString::as_str)
                .collect::<Vec<_>>()
                .join(", "),
        }),
    }
}

/// Checks if a package's effective USE differs from its installed VDB USE flags.
/// Per Portage `--newuse` / `--changed-use`: masked, forced, and implicit IUSE flags do not
/// trigger spurious rebuilds when added to or removed from `IUSE`.
pub(crate) fn use_flags_changed(
    record: &EbuildRecord,
    eff: &EffectiveUse,
    installed: &InstalledPkg,
    config: &PortageConfig,
    newuse: bool,
) -> bool {
    let is_locked = |flag: &str| {
        eff.masked.contains(flag)
            || eff.forced.contains(flag)
            || config.implicit_iuse.contains(flag)
    };

    let cur_iuse: FxHashSet<&str> = record
        .meta
        .iuse
        .iter()
        .map(|f| f.trim_start_matches(['+', '-']))
        .collect();
    let old_iuse: FxHashSet<&str> = installed
        .iuse
        .iter()
        .map(|f| f.trim_start_matches(['+', '-']))
        .collect();

    if newuse {
        for flag in cur_iuse.symmetric_difference(&old_iuse) {
            if !is_locked(flag) {
                return true;
            }
        }
    }

    for flag in &cur_iuse {
        if !newuse && !old_iuse.contains(flag) {
            continue;
        }
        let now_on = eff.enabled.contains(*flag);
        let was_on = installed.use_flags.contains(*flag);
        if now_on != was_on {
            return true;
        }
    }
    false
}
