use std::collections::VecDeque;
use std::fs;
use std::path::PathBuf;
use std::sync::{Condvar, Mutex};
use std::time::Duration;

use indicatif::{ProgressBar, ProgressStyle};
use rmerge_config::PortageConfig;
use rmerge_ebuild::EbuildRunner;
use rmerge_fetch::{DistfileTask, DownloadOptions, build_distfile_tasks, fetch_distfiles};
use rmerge_merge::merge_image;
use rmerge_pms::dep::{flatten_active_items, parse_src_uri};
use rmerge_pms::{Atom, Cpv, Manifest};
use rmerge_repo::{GpkgBuilder, RepoIndex, Vdb, WorldFile};
use rmerge_solver::{MergePlan, PlannedAction};
use rustc_hash::FxHashMap;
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

/// Execution options for applying a resolved `MergePlan` with DAG build concurrency.
#[derive(Debug, Clone)]
pub struct ExecuteOptions {
    pub jobs: usize,
    pub load_average: Option<f64>,
    pub download: DownloadOptions,
    pub oneshot: bool,
    pub buildpkg: bool,
    pub run_tests: bool,
    pub quiet: bool,
    pub keep_work: bool,
}

impl Default for ExecuteOptions {
    fn default() -> Self {
        Self {
            jobs: 1,
            load_average: None,
            download: DownloadOptions::default(),
            oneshot: false,
            buildpkg: false,
            run_tests: false,
            quiet: false,
            keep_work: false,
        }
    }
}

struct SchedulerState {
    ready: VecDeque<usize>,
    remaining_deps: Vec<usize>,
    dependents: Vec<Vec<usize>>,
    active_workers: usize,
    completed: usize,
    failed: Option<EngineError>,
    protected_configs: Vec<PathBuf>,
    preserved_libs: Vec<PathBuf>,
}

/// Executes a resolved `MergePlan` with:
/// 1. Parallel multi-file + multi-thread Range distfile prefetch across the entire plan.
/// 2. Dependency-respecting parallel DAG build workers (`--jobs` / `--load-average`).
/// 3. Strictly serialized atomic `${D}` -> `${ROOT}` + VDB merge commits.
/// 4. Scoped thread joining guaranteeing clean process termination.
pub fn execute_plan(
    plan: &MergePlan,
    explicit_targets: &[Atom],
    config: &PortageConfig,
    index: &RepoIndex,
    vdb: &mut Vdb,
    opts: &ExecuteOptions,
    t: Text,
) -> Result<(), EngineError> {
    if plan.actions.is_empty() {
        return Ok(());
    }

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

    // Stage 1: Collect & prefetch all distfiles across the plan concurrently.
    let (all_tasks, per_action_distfiles) = collect_plan_distfiles(plan, index)?;
    if !all_tasks.is_empty() {
        pb.set_message(format!("{} ({})", t.fetching(), all_tasks.len()));
        fetch_distfiles(&all_tasks, config, &opts.download)?;
    }

    // Stage 2: Build DAG readiness graph from `PlannedAction::build_deps`.
    let n = plan.actions.len();
    let cpv_to_idx: FxHashMap<&Cpv, usize> = plan
        .actions
        .iter()
        .enumerate()
        .map(|(i, a)| (&a.cpv, i))
        .collect();

    let mut remaining_deps = vec![0usize; n];
    let mut dependents = vec![Vec::new(); n];
    for (idx, action) in plan.actions.iter().enumerate() {
        for dep in &action.build_deps {
            if let Some(&dep_idx) = cpv_to_idx.get(dep)
                && dep_idx != idx
            {
                remaining_deps[idx] += 1;
                dependents[dep_idx].push(idx);
            }
        }
    }

    let mut ready = VecDeque::new();
    for (idx, &deg) in remaining_deps.iter().enumerate() {
        if deg == 0 {
            ready.push_back(idx);
        }
    }

    let max_workers = opts.jobs.max(1).min(n);
    let state = Mutex::new(SchedulerState {
        ready,
        remaining_deps,
        dependents,
        active_workers: 0,
        completed: 0,
        failed: None,
        protected_configs: Vec::new(),
        preserved_libs: Vec::new(),
    });
    let condvar = Condvar::new();
    let merge_vdb = Mutex::new(Vdb::from_packages(vdb.packages.clone()));

    std::thread::scope(|scope| {
        for _ in 0..max_workers {
            scope.spawn(|| {
                worker_loop(
                    plan,
                    &per_action_distfiles,
                    config,
                    index,
                    opts,
                    &state,
                    &condvar,
                    &merge_vdb,
                    &pb,
                    t,
                );
            });
        }
    });

    // Update caller's VDB with final merged state.
    if let Ok(final_vdb) = merge_vdb.into_inner() {
        *vdb = final_vdb;
    }

    let final_state = state.into_inner().expect("scheduler mutex poisoned");
    if let Some(err) = final_state.failed {
        pb.abandon();
        return Err(err);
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

    ui::print_post_merge_notices(
        &final_state.protected_configs,
        &final_state.preserved_libs,
        t,
    );
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn worker_loop(
    plan: &MergePlan,
    per_action_distfiles: &[Vec<String>],
    config: &PortageConfig,
    index: &RepoIndex,
    opts: &ExecuteOptions,
    state: &Mutex<SchedulerState>,
    condvar: &Condvar,
    merge_vdb: &Mutex<Vdb>,
    pb: &ProgressBar,
    t: Text,
) {
    loop {
        // Acquire next ready job while respecting `--load-average` throttling.
        let job_idx = {
            let mut guard = state.lock().expect("scheduler mutex poisoned");
            loop {
                if guard.failed.is_some() || guard.completed == plan.actions.len() {
                    return;
                }
                if let Some(idx) = guard.ready.pop_front() {
                    // Throttle new concurrent builds if system 1m load >= limit (always allow 1).
                    if guard.active_workers > 0
                        && let Some(max_load) = opts.load_average
                        && read_load_average_1m().is_some_and(|load| load >= max_load)
                    {
                        guard.ready.push_front(idx);
                        drop(guard);
                        std::thread::sleep(Duration::from_millis(250));
                        guard = state.lock().expect("scheduler mutex poisoned");
                        continue;
                    }
                    guard.active_workers += 1;
                    break idx;
                }
                if guard.active_workers == 0 {
                    // All remaining work unreachable (should not happen on valid DAG).
                    return;
                }
                guard = condvar.wait(guard).expect("scheduler condvar poisoned");
            }
        };

        let action = &plan.actions[job_idx];
        let outcome = build_and_merge_single(
            action,
            &per_action_distfiles[job_idx],
            config,
            index,
            merge_vdb,
            opts,
            pb,
            t,
        );

        let mut guard = state.lock().expect("scheduler mutex poisoned");
        guard.active_workers = guard.active_workers.saturating_sub(1);
        match outcome {
            Ok((protected, preserved)) => {
                guard.protected_configs.extend(protected);
                guard.preserved_libs.extend(preserved);
                guard.completed += 1;
                pb.inc(1);

                let unlocked = std::mem::take(&mut guard.dependents[job_idx]);
                for dep_idx in unlocked {
                    guard.remaining_deps[dep_idx] = guard.remaining_deps[dep_idx].saturating_sub(1);
                    if guard.remaining_deps[dep_idx] == 0 {
                        guard.ready.push_back(dep_idx);
                    }
                }
            }
            Err(err) => {
                if guard.failed.is_none() {
                    guard.failed = Some(err);
                }
            }
        }
        condvar.notify_all();
    }
}

#[allow(clippy::too_many_arguments)]
fn build_and_merge_single(
    action: &PlannedAction,
    distfile_names: &[String],
    config: &PortageConfig,
    index: &RepoIndex,
    merge_vdb: &Mutex<Vdb>,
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

    // Build phase runs completely in parallel across workers using an immutable VDB snapshot.
    pb.set_message(format!("{} {}", t.building(), action.cpv));
    let vdb_snapshot = {
        let guard = merge_vdb.lock().expect("vdb mutex poisoned");
        Vdb::from_packages(guard.packages.clone())
    };
    let runner = EbuildRunner::new(config, &vdb_snapshot);
    let (build_dirs, env_bz2) = runner.build_package(
        record,
        repo_root,
        &action.use_state,
        distfile_names,
        opts.run_tests,
    )?;

    // Optional GLEP 78 GPKG packaging also runs in parallel before entering the merge gate.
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

    // Serialized atomic merge + VDB commit gate (prevents any filesystem/VDB races).
    pb.set_message(format!("{} {}", t.merging(), action.cpv));
    let ebuild_path = record.ebuild_path(repo_root);
    let report = {
        let mut vdb_guard = merge_vdb.lock().expect("vdb mutex poisoned");
        let replacing = action
            .replacing
            .as_ref()
            .and_then(|old_cpv| vdb_guard.get_cpv(old_cpv));
        let rep = merge_image(
            &build_dirs.image,
            record,
            Some(&ebuild_path),
            &action.use_state,
            &env_bz2,
            replacing,
            config,
            &vdb_guard,
        )?;
        *vdb_guard = Vdb::load(&config.paths.vdb_dir())?;
        rep
    };

    if !opts.keep_work {
        let _ = build_dirs.cleanup();
    }

    Ok((report.protected_configs, report.preserved_libs))
}

fn collect_plan_distfiles(
    plan: &MergePlan,
    index: &RepoIndex,
) -> Result<(Vec<DistfileTask>, Vec<Vec<String>>), EngineError> {
    let mut all_tasks: Vec<DistfileTask> = Vec::new();
    let mut per_action: Vec<Vec<String>> = Vec::with_capacity(plan.actions.len());

    for action in &plan.actions {
        let record = index
            .versions_for(&action.cpv.key())
            .find(|r| r.cpv == action.cpv && r.repo == action.repo)
            .ok_or_else(|| EngineError::MissingRecord(action.cpv.to_string()))?;
        let repo_root = index
            .repo_root(&action.repo)
            .ok_or_else(|| EngineError::MissingRepoRoot(action.repo.to_string()))?;

        let mut names = Vec::new();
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
            for task in tasks {
                names.push(task.filename.clone());
                if !all_tasks.iter().any(|t| t.filename == task.filename) {
                    all_tasks.push(task);
                }
            }
        }
        per_action.push(names);
    }

    Ok((all_tasks, per_action))
}

fn read_load_average_1m() -> Option<f64> {
    let raw = fs::read_to_string("/proc/loadavg").ok()?;
    raw.split_whitespace().next()?.parse::<f64>().ok()
}
