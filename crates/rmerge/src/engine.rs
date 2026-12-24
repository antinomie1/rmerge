use std::fs;
use std::path::PathBuf;

use indicatif::{ProgressBar, ProgressStyle};
use rmerge_config::PortageConfig;
use rmerge_ebuild::EbuildRunner;
use rmerge_fetch::{build_distfile_tasks, fetch_distfiles};
use rmerge_merge::merge_image;
use rmerge_pms::dep::{flatten_active_items, parse_src_uri};
use rmerge_pms::{Atom, Manifest};
use rmerge_repo::{GpkgBuilder, RepoIndex, Vdb, WorldFile};
use rmerge_solver::{MergePlan, PlannedAction};
use thiserror::Error;

use crate::i18n::Text;
use crate::ui;

#[derive(Debug, Error)]
pub enum EngineError {
    #[error("package record disappeared from index: {0}")]
    MissingRecord(String),
    #[error("repository root not found: {0}")]
    MissingRepoRoot(String),
    #[error("fetch error: {0}")]
    Fetch(#[from] rmerge_fetch::FetchError),
    #[error("ebuild error: {0}")]
    Ebuild(#[from] rmerge_ebuild::EbuildError),
    #[error("merge error: {0}")]
    Merge(#[from] rmerge_merge::MergeError),
    #[error("repo error: {0}")]
    Repo(#[from] rmerge_repo::RepoError),
}

/// Execution options for applying a resolved `MergePlan`.
#[derive(Debug, Clone, Default)]
pub struct ExecuteOptions {
    pub oneshot: bool,
    pub buildpkg: bool,
    pub run_tests: bool,
    pub quiet: bool,
    pub keep_work: bool,
}

/// Executes a resolved `MergePlan` in topological order:
/// fetch distfiles -> run ebuild phases -> optional GPKG pack -> atomic merge -> update `world`.
pub fn execute_plan(
    plan: &MergePlan,
    explicit_targets: &[Atom],
    config: &PortageConfig,
    index: &RepoIndex,
    vdb: &mut Vdb,
    opts: &ExecuteOptions,
    t: Text,
) -> Result<(), EngineError> {
    let pb = if opts.quiet {
        ProgressBar::hidden()
    } else {
        let bar = ProgressBar::new(plan.actions.len() as u64);
        bar.set_style(
            ProgressStyle::with_template("  [{bar:28.cyan/blue}] {pos}/{len} {msg}")
                .unwrap_or_else(|_| ProgressStyle::default_bar())
                .progress_chars("##-"),
        );
        bar
    };

    let mut all_protected: Vec<PathBuf> = Vec::new();
    let mut all_preserved: Vec<PathBuf> = Vec::new();

    for action in &plan.actions {
        pb.set_message(format!("{} {}", t.fetching(), action.cpv));
        let (protected, preserved) = execute_single(action, config, index, vdb, opts, &pb, t)?;
        all_protected.extend(protected);
        all_preserved.extend(preserved);
        pb.inc(1);
    }

    pb.finish_with_message(t.done().to_owned());

    // Record explicit non-oneshot targets in `/var/lib/portage/world`.
    if !opts.oneshot && !explicit_targets.is_empty() {
        let world_path = config.paths.world_file();
        let mut world = WorldFile::load(&world_path)?;
        let mut modified = false;
        for atom in explicit_targets {
            if !atom.is_blocker() && world.add(atom.key().to_string()) {
                modified = true;
            }
        }
        if modified {
            world.save(&world_path)?;
        }
    }

    ui::print_post_merge_notices(&all_protected, &all_preserved, t);
    Ok(())
}

fn execute_single(
    action: &PlannedAction,
    config: &PortageConfig,
    index: &RepoIndex,
    vdb: &mut Vdb,
    opts: &ExecuteOptions,
    pb: &ProgressBar,
    t: Text,
) -> Result<(Vec<PathBuf>, Vec<PathBuf>), EngineError> {
    let record = index
        .versions_for(&action.cpv.key())
        .find(|r| r.cpv == action.cpv && r.repo == action.repo)
        .ok_or_else(|| EngineError::MissingRecord(action.cpv.to_string()))?;

    let repo_root = index
        .repo_root(&action.repo)
        .ok_or_else(|| EngineError::MissingRepoRoot(action.repo.to_string()))?;

    // 1. Parse SRC_URI and Manifest, fetch & verify distfiles in parallel.
    let mut distfile_names = Vec::new();
    if !record.meta.src_uri.is_empty()
        && let Ok(src_ast) = parse_src_uri(&record.meta.src_uri)
    {
        let mut active_uris = Vec::new();
        flatten_active_items(
            &src_ast,
            |f| action.use_state.is_enabled(f),
            &mut active_uris,
        );
        let manifest = fs::read_to_string(record.manifest_path(repo_root))
            .ok()
            .and_then(|s| Manifest::parse(&s).ok());
        let tasks = build_distfile_tasks(&active_uris, manifest.as_ref());
        distfile_names = tasks.iter().map(|t| t.filename.clone()).collect();
        if !tasks.is_empty() {
            fetch_distfiles(&tasks, config)?;
        }
    }

    // 2. Execute ebuild build phases in clean-room Bash + sandbox.
    pb.set_message(format!("{} {}", t.building(), action.cpv));
    let runner = EbuildRunner::new(config, vdb);
    let (build_dirs, env_bz2) = runner.build_package(
        record,
        repo_root,
        &action.use_state,
        &distfile_names,
        opts.run_tests,
    )?;

    // 3. Optionally package GLEP 78 GPKG binary archive (`--buildpkg`).
    if opts.buildpkg {
        let gpkg_out = config
            .pkgdir
            .join(record.cpv.category.as_str())
            .join(record.cpv.package.as_str())
            .join(format!("{}.gpkg.tar", record.cpv.pf()));
        let mut builder = GpkgBuilder::new(&record.cpv.pf(), None);
        builder.add_metadata("PF", record.cpv.pf().into_bytes());
        builder.add_metadata("SLOT", record.meta.slot.to_string().into_bytes());
        builder.add_metadata("EAPI", record.meta.eapi.to_string().into_bytes());
        if !env_bz2.is_empty() {
            builder.add_metadata("environment.bz2", env_bz2.clone());
        }
        builder.build(&build_dirs.image, &gpkg_out)?;
    }

    // 4. Atomically merge `${D}` into `${ROOT}` and commit Portage VDB.
    pb.set_message(format!("{} {}", t.merging(), action.cpv));
    let replacing = action
        .replacing
        .as_ref()
        .and_then(|old_cpv| vdb.get_cpv(old_cpv));
    let ebuild_path = record.ebuild_path(repo_root);
    let report = merge_image(
        &build_dirs.image,
        record,
        Some(&ebuild_path),
        &action.use_state,
        &env_bz2,
        replacing,
        config,
        vdb,
    )?;

    if !opts.keep_work {
        let _ = build_dirs.cleanup();
    }

    // Reload VDB incrementally so subsequent packages in the plan see the newly installed package.
    *vdb = Vdb::load(&config.paths.vdb_dir())?;

    Ok((report.protected_configs, report.preserved_libs))
}
