use std::collections::VecDeque;
use std::fs;
use std::path::PathBuf;
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use indicatif::{MultiProgress, ProgressBar, ProgressStyle};
use owo_colors::{OwoColorize, Stream, Style};
use rmerge_config::PortageConfig;
use rmerge_ebuild::{BuildHooks, EbuildRunner};
use rmerge_fetch::{
    DistfileTask, DownloadOptions, build_distfile_tasks_with_restrict, fetch_distfiles_in,
    fetch_url_to_file_in,
};
use rmerge_merge::merge_image;
use rmerge_pms::dep::{flatten_active_items, parse_req_use, parse_src_uri};
use rmerge_pms::{Atom, Cpv, Manifest};
use rmerge_repo::binpkg::{
    BinHostIndex, SignatureStatus, read_binpkg_metadata, unpack_binpkg_image,
    update_local_packages_index, verify_gpkg_signature,
};
use rmerge_repo::crypto::compute_file_digests;
use rmerge_repo::{GpkgBuilder, RepoIndex, Vdb, WorldFile};
use rmerge_solver::{MergePlan, PlannedAction};
use rustc_hash::{FxHashMap, FxHashSet};
use thiserror::Error;

use crate::i18n::Text;
use crate::ui;

type MergeNotices = (Vec<PathBuf>, Vec<PathBuf>);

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
    #[error("binary package required (--usepkgonly/--getbinpkgonly) but unavailable for {0}")]
    BinPkgRequired(String),
}

/// Execution options for applying a resolved `MergePlan` with DAG build concurrency.
#[derive(Debug, Clone)]
pub struct ExecuteOptions {
    pub jobs: usize,
    pub load_average: Option<f64>,
    pub download: DownloadOptions,
    pub fetchonly: bool,
    pub fetch_all_uri: bool,
    pub oneshot: bool,
    pub usepkg: bool,
    pub usepkgonly: bool,
    pub getbinpkg: bool,
    pub getbinpkgonly: bool,
    pub binpkg_respect_use: bool,
    pub buildpkg: bool,
    pub buildpkgonly: bool,
    pub keep_going: bool,
    pub run_tests: bool,
    pub quiet: bool,
    pub quiet_build: bool,
    pub keep_work: bool,
}

impl Default for ExecuteOptions {
    fn default() -> Self {
        Self {
            jobs: 1,
            load_average: None,
            download: DownloadOptions::default(),
            fetchonly: false,
            fetch_all_uri: false,
            oneshot: false,
            usepkg: false,
            usepkgonly: false,
            getbinpkg: false,
            getbinpkgonly: false,
            binpkg_respect_use: true,
            buildpkg: false,
            buildpkgonly: false,
            keep_going: false,
            run_tests: false,
            quiet: false,
            quiet_build: false,
            keep_work: false,
        }
    }
}

/// Tracks active worker stages so the persistent bottom progress bar always shows live status.
struct ActiveTracker {
    slots: Mutex<Vec<(usize, String, String)>>,
}

impl ActiveTracker {
    const fn new() -> Self {
        Self {
            slots: Mutex::new(Vec::new()),
        }
    }

    fn set(&self, job_idx: usize, cpv: &str, stage: String, pb: &ProgressBar, t: Text) {
        if let Ok(mut guard) = self.slots.lock() {
            if let Some(entry) = guard.iter_mut().find(|(id, _, _)| *id == job_idx) {
                entry.2 = stage;
            } else {
                guard.push((job_idx, cpv.to_owned(), stage));
            }
            pb.set_message(Self::format_message(&guard, t));
        }
    }

    fn clear(&self, job_idx: usize, pb: &ProgressBar, t: Text) {
        if let Ok(mut guard) = self.slots.lock() {
            guard.retain(|(id, _, _)| *id != job_idx);
            if !guard.is_empty() {
                pb.set_message(Self::format_message(&guard, t));
            }
        }
    }

    fn format_message(slots: &[(usize, String, String)], t: Text) -> String {
        match slots {
            [] => t.preparing().to_owned(),
            [(_, cpv, stage)] => format!("{stage}: {cpv}"),
            many => {
                let items: Vec<String> = many
                    .iter()
                    .take(2)
                    .map(|(_, cpv, stage)| {
                        let short = cpv.rsplit('/').next().unwrap_or(cpv);
                        format!("{short} ({stage})")
                    })
                    .collect();
                let extra = if many.len() > 2 {
                    format!(" +{}", many.len() - 2)
                } else {
                    String::new()
                };
                format!(
                    "{} | {}{extra}",
                    t.format_active_jobs(many.len()),
                    items.join(", ")
                )
            }
        }
    }
}

struct ExecUi<'a> {
    multi: &'a MultiProgress,
    overall_pb: &'a ProgressBar,
    tracker: &'a ActiveTracker,
    stream_build_output: bool,
    t: Text,
}

fn emit_line(multi: &MultiProgress, quiet: bool, msg: &str) {
    if quiet {
        return;
    }
    if multi.is_hidden() {
        eprintln!("{msg}");
    } else {
        multi.suspend(|| eprintln!("{msg}"));
    }
}

fn style_err(text: &str, style: Style) -> String {
    format!(
        "{}",
        text.if_supports_color(Stream::Stderr, |s| s.style(style))
    )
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

    // Create a single `MultiProgress` with a persistent bottom overall progress bar.
    // All download bars, compiler lines, and status notices render cleanly above it.
    let multi = MultiProgress::new();
    if opts.quiet {
        multi.set_draw_target(indicatif::ProgressDrawTarget::hidden());
    }
    let overall_pb = if opts.quiet {
        ProgressBar::hidden()
    } else {
        let bar = multi.add(ProgressBar::new(plan.actions.len() as u64));
        bar.set_style(
            ProgressStyle::with_template(
                "  {spinner:.cyan.bold} [{bar:26.cyan/blue}] {pos}/{len} ({elapsed_precise}) {msg}",
            )
            .unwrap_or_else(|_| ProgressStyle::default_bar())
            .progress_chars("##-"),
        );
        bar.enable_steady_tick(Duration::from_millis(120));
        bar.set_message(t.preparing().to_owned());
        bar
    };
    let tracker = ActiveTracker::new();
    let stream_build_output = !opts.quiet && !opts.quiet_build && opts.jobs <= 1;
    let exec_ui = ExecUi {
        multi: &multi,
        overall_pb: &overall_pb,
        tracker: &tracker,
        stream_build_output,
        t,
    };

    // Stage 1: Collect & prefetch distfiles for actions building from source,
    // inserting per-file progress bars above the pinned bottom overall bar.
    let (all_tasks, per_action_distfiles) =
        collect_plan_distfiles(plan, index, opts.fetch_all_uri)?;
    if !all_tasks.is_empty() {
        overall_pb.set_message(format!("{} ({})", t.fetching(), all_tasks.len()));
        if let Err(e) = fetch_distfiles_in(
            &all_tasks,
            config,
            &opts.download,
            &multi,
            Some(&overall_pb),
        ) {
            overall_pb.finish_and_clear();
            return Err(e.into());
        }
    }

    // Load matching binhost metadata for any actions marked `is_binpkg`.
    let local_only = (opts.usepkg || opts.usepkgonly) && !opts.getbinpkg && !opts.getbinpkgonly;
    let binpkg_cpvs: FxHashSet<String> = plan
        .actions
        .iter()
        .filter(|a| a.is_binpkg)
        .map(|a| a.cpv.to_string())
        .collect();
    let binhost = if binpkg_cpvs.is_empty() {
        BinHostIndex::default()
    } else {
        BinHostIndex::load_for_cpvs_with_mode(config, &binpkg_cpvs, !local_only)
    };

    let dead_binhosts: Mutex<FxHashSet<String>> = Mutex::new(FxHashSet::default());

    if opts.fetchonly || opts.fetch_all_uri {
        for (idx, action) in plan.actions.iter().enumerate() {
            if action.is_binpkg {
                let record = index
                    .versions_for(&action.cpv.key())
                    .find(|r| r.cpv == action.cpv && r.repo == action.repo)
                    .ok_or_else(|| EngineError::MissingRecord(action.cpv.to_string()))?;
                let _ = fetch_binpkg_only(
                    idx,
                    action,
                    record,
                    config,
                    &binhost,
                    &dead_binhosts,
                    opts,
                    &exec_ui,
                );
                tracker.clear(idx, &overall_pb, t);
            }
            overall_pb.inc(1);
        }
        overall_pb.finish_with_message(t.done().to_owned());
        return Ok(());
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
                    &binhost,
                    &dead_binhosts,
                    opts,
                    &state,
                    &condvar,
                    &merge_vdb,
                    &exec_ui,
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
        overall_pb.finish_and_clear();
        return Err(err);
    }

    overall_pb.set_style(
        ProgressStyle::with_template(
            "  [{bar:26.green/blue}] {pos}/{len} ({elapsed_precise}) {msg}",
        )
        .unwrap_or_else(|_| ProgressStyle::default_bar())
        .progress_chars("##-"),
    );
    overall_pb.finish_with_message(t.done().to_owned());

    // Record explicit non-oneshot targets in `/var/lib/portage/world` (skipped for `-B`).
    if !opts.oneshot && !opts.buildpkgonly && !explicit_targets.is_empty() {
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
    binhost: &BinHostIndex,
    dead_binhosts: &Mutex<FxHashSet<String>>,
    opts: &ExecuteOptions,
    state: &Mutex<SchedulerState>,
    condvar: &Condvar,
    merge_vdb: &Mutex<Vdb>,
    exec_ui: &ExecUi<'_>,
) {
    loop {
        // Acquire next ready job while respecting `--load-average` throttling.
        let job_idx = {
            let mut guard = state.lock().expect("scheduler mutex poisoned");
            loop {
                if (!opts.keep_going && guard.failed.is_some())
                    || guard.completed == plan.actions.len()
                {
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
        let t_pkg = Instant::now();
        let outcome = build_and_merge_single(
            job_idx,
            action,
            &per_action_distfiles[job_idx],
            config,
            index,
            binhost,
            dead_binhosts,
            merge_vdb,
            opts,
            exec_ui,
        );
        exec_ui
            .tracker
            .clear(job_idx, exec_ui.overall_pb, exec_ui.t);

        let mut guard = state.lock().expect("scheduler mutex poisoned");
        guard.active_workers = guard.active_workers.saturating_sub(1);
        match outcome {
            Ok(((protected, preserved), used_binpkg)) => {
                guard.protected_configs.extend(protected);
                guard.preserved_libs.extend(preserved);
                guard.completed += 1;
                let mode = if used_binpkg { "bin" } else { "src" };
                emit_line(
                    exec_ui.multi,
                    opts.quiet,
                    &format!(
                        "  {} {} {} {}",
                        style_err("[ok]", Style::new().green().bold()),
                        style_err(&format!("[{mode}]"), Style::new().dimmed()),
                        style_err(&action.cpv.to_string(), Style::new().bold()),
                        style_err(
                            &format!("({:.1}s)", t_pkg.elapsed().as_secs_f64()),
                            Style::new().dimmed()
                        ),
                    ),
                );
                exec_ui.overall_pb.inc(1);

                let unlocked = std::mem::take(&mut guard.dependents[job_idx]);
                for dep_idx in unlocked {
                    guard.remaining_deps[dep_idx] = guard.remaining_deps[dep_idx].saturating_sub(1);
                    if guard.remaining_deps[dep_idx] == 0 {
                        guard.ready.push_back(dep_idx);
                    }
                }
            }
            Err(err) => {
                if opts.keep_going {
                    emit_line(
                        exec_ui.multi,
                        opts.quiet,
                        &format!(
                            "  {} {} failed: {err}",
                            style_err("[!]", Style::new().yellow().bold()),
                            action.cpv
                        ),
                    );
                }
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
    job_idx: usize,
    action: &PlannedAction,
    distfile_names: &[String],
    config: &PortageConfig,
    index: &RepoIndex,
    binhost: &BinHostIndex,
    dead_binhosts: &Mutex<FxHashSet<String>>,
    merge_vdb: &Mutex<Vdb>,
    opts: &ExecuteOptions,
    exec_ui: &ExecUi<'_>,
) -> Result<(MergeNotices, bool), EngineError> {
    let cpv_str = action.cpv.to_string();
    let record = index
        .versions_for(&action.cpv.key())
        .find(|r| r.cpv == action.cpv && r.repo == action.repo)
        .ok_or_else(|| EngineError::MissingRecord(cpv_str.clone()))?;

    let repo_root = index
        .repo_root(&action.repo)
        .ok_or_else(|| EngineError::MissingRepoRoot(action.repo.to_string()))?;

    // Fast path: download, verify, unpack, and atomically merge prebuilt GPKG/XPAK binpkg.
    if action.is_binpkg
        && let Some(report) = try_install_binpkg(
            job_idx,
            action,
            record,
            repo_root,
            config,
            binhost,
            dead_binhosts,
            merge_vdb,
            opts,
            exec_ui,
        )?
    {
        return Ok((report, true));
    }

    if opts.usepkgonly || opts.getbinpkgonly {
        return Err(EngineError::BinPkgRequired(cpv_str));
    }

    // Source fallback: if this action originally targeted a binpkg, notify clearly and fetch distfiles.
    if action.is_binpkg {
        emit_line(
            exec_ui.multi,
            opts.quiet,
            &format!(
                "  {} {}: {}",
                style_err("[!]", Style::new().yellow().bold()),
                style_err(&cpv_str, Style::new().bold()),
                exec_ui.t.binpkg_fallback_to_source(),
            ),
        );
    }
    if action.is_binpkg && !distfile_names.is_empty() {
        let manifest = fs::read_to_string(record.manifest_path(repo_root))
            .ok()
            .and_then(|s| Manifest::parse(&s).ok());
        if let Ok(src_ast) = parse_src_uri(&record.meta.src_uri) {
            let mut active = Vec::new();
            flatten_active_items(&src_ast, |f| action.use_state.is_enabled(f), &mut active);
            let (mirror_restricted, primary_uri) =
                eval_restrict_flags(&record.meta.restrict, |f| action.use_state.is_enabled(f));
            let tasks = build_distfile_tasks_with_restrict(
                &active,
                manifest.as_ref(),
                mirror_restricted,
                primary_uri,
            );
            if !tasks.is_empty() {
                exec_ui.tracker.set(
                    job_idx,
                    &cpv_str,
                    exec_ui.t.fetching().to_owned(),
                    exec_ui.overall_pb,
                    exec_ui.t,
                );
                fetch_distfiles_in(
                    &tasks,
                    config,
                    &opts.download,
                    exec_ui.multi,
                    Some(exec_ui.overall_pb),
                )?;
            }
        }
    }

    // Build phase runs with live phase updates on the pinned bottom bar, and streams
    // stdout/stderr above the bar whenever sequential non-quiet mode is active.
    exec_ui.tracker.set(
        job_idx,
        &cpv_str,
        exec_ui.t.building().to_owned(),
        exec_ui.overall_pb,
        exec_ui.t,
    );
    let vdb_snapshot = {
        let guard = merge_vdb.lock().expect("vdb mutex poisoned");
        Vdb::from_packages(guard.packages.clone())
    };
    let runner = EbuildRunner::new(config, &vdb_snapshot);

    let on_phase = |phase: rmerge_ebuild::EbuildPhase| {
        let phase_name = phase.func_name();
        exec_ui.tracker.set(
            job_idx,
            &cpv_str,
            format!("{} ({phase_name})", exec_ui.t.building()),
            exec_ui.overall_pb,
            exec_ui.t,
        );
        if exec_ui.stream_build_output {
            emit_line(
                exec_ui.multi,
                false,
                &format!(
                    "  {} {} {}",
                    style_err(">>>", Style::new().cyan().bold()),
                    style_err(&cpv_str, Style::new().bold()),
                    style_err(&format!(":: {phase_name}"), Style::new().dimmed()),
                ),
            );
        }
    };
    let on_output_line = |line: &str| {
        emit_line(exec_ui.multi, false, line);
    };
    let hooks = BuildHooks {
        on_phase: Some(&on_phase),
        on_output_line: exec_ui
            .stream_build_output
            .then_some(&on_output_line as &(dyn Fn(&str) + Sync)),
    };

    let (build_dirs, env_bz2) = runner.build_package_with_hooks(
        record,
        repo_root,
        &action.use_state,
        distfile_names,
        opts.run_tests,
        &hooks,
    )?;

    // Optional GLEP 78 GPKG packaging also runs in parallel before entering the merge gate.
    if opts.buildpkg || opts.buildpkgonly {
        exec_ui.tracker.set(
            job_idx,
            &cpv_str,
            exec_ui.t.packaging().to_owned(),
            exec_ui.overall_pb,
            exec_ui.t,
        );
        let gpkg_out = config
            .pkgdir
            .join(record.cpv.category.as_str())
            .join(record.cpv.package.as_str())
            .join(format!("{}-1.gpkg.tar", record.cpv.pf()));
        let mut builder = GpkgBuilder::new(&record.cpv.pf(), Some(1));
        let mut use_sorted: Vec<&str> = action
            .use_state
            .enabled
            .iter()
            .map(compact_str::CompactString::as_str)
            .collect();
        use_sorted.sort_unstable();
        builder.add_metadata("PF", record.cpv.pf().into_bytes());
        builder.add_metadata("SLOT", record.meta.slot.to_string().into_bytes());
        builder.add_metadata("EAPI", record.meta.eapi.to_string().into_bytes());
        builder.add_metadata("BUILD_ID", b"1".to_vec());
        builder.add_metadata("repository", record.repo.as_bytes().to_vec());
        builder.add_metadata("USE", use_sorted.join(" ").into_bytes());
        builder.add_metadata(
            "IUSE",
            record
                .meta
                .iuse
                .iter()
                .map(compact_str::CompactString::as_str)
                .collect::<Vec<_>>()
                .join(" ")
                .into_bytes(),
        );
        if !record.meta.rdepend.is_empty() {
            builder.add_metadata("RDEPEND", record.meta.rdepend.as_bytes().to_vec());
        }
        if !env_bz2.is_empty() {
            builder.add_metadata("environment.bz2", env_bz2.clone());
        }
        builder.build(&build_dirs.image, &gpkg_out)?;
        let _ = update_local_packages_index(
            &config.pkgdir,
            record,
            &gpkg_out,
            &action.use_state,
            Some(1),
        );
        if opts.buildpkgonly {
            if !opts.keep_work {
                let _ = build_dirs.cleanup();
            }
            return Ok(((Vec::new(), Vec::new()), false));
        }
    }

    // Serialized atomic merge + PMS `pkg_preinst` / `pkg_prerm` / `pkg_postrm` / `pkg_postinst` gate.
    exec_ui.tracker.set(
        job_idx,
        &cpv_str,
        exec_ui.t.merging().to_owned(),
        exec_ui.overall_pb,
        exec_ui.t,
    );
    let ebuild_path = record.ebuild_path(repo_root);
    let report = {
        let mut vdb_guard = merge_vdb.lock().expect("vdb mutex poisoned");
        let replacing_pkg = action
            .replacing
            .as_ref()
            .and_then(|old_cpv| vdb_guard.get_cpv(old_cpv))
            .cloned();
        let replacing_snap = replacing_pkg
            .as_ref()
            .map(rmerge_ebuild::VdbHookSnapshot::capture);
        let replacing_vers = replacing_pkg
            .as_ref()
            .map(|old| old.cpv.version.to_string())
            .unwrap_or_default();
        let new_pvr = record.cpv.version.to_string();

        let hook_runner = EbuildRunner::new(config, &vdb_guard);
        hook_runner.run_pkg_merge_hook(
            record,
            repo_root,
            &action.use_state,
            rmerge_ebuild::EbuildPhase::Preinst,
            "source",
            &replacing_vers,
            &build_dirs.image,
            &env_bz2,
            Some(&build_dirs),
            &hooks,
        )?;
        if let (Some(old), Some(snap)) = (&replacing_pkg, &replacing_snap)
            && let Err(e) = hook_runner.run_vdb_unmerge_hook_with_snapshot(
                old,
                snap,
                rmerge_ebuild::EbuildPhase::Prerm,
                &new_pvr,
                &hooks,
            )
        {
            emit_line(
                exec_ui.multi,
                opts.quiet,
                &format!(
                    "  {} pkg_prerm {}: {e}",
                    style_err("[!]", Style::new().yellow().bold()),
                    old.cpv
                ),
            );
        }

        let rep = merge_image(
            &build_dirs.image,
            record,
            Some(&ebuild_path),
            &action.use_state,
            &env_bz2,
            replacing_pkg.as_ref(),
            config,
            &vdb_guard,
        )?;
        *vdb_guard = Vdb::load(&config.paths.vdb_dir())?;

        let post_runner = EbuildRunner::new(config, &vdb_guard);
        if let (Some(old), Some(snap)) = (&replacing_pkg, &replacing_snap)
            && let Err(e) = post_runner.run_vdb_unmerge_hook_with_snapshot(
                old,
                snap,
                rmerge_ebuild::EbuildPhase::Postrm,
                &new_pvr,
                &hooks,
            )
        {
            emit_line(
                exec_ui.multi,
                opts.quiet,
                &format!(
                    "  {} pkg_postrm {}: {e}",
                    style_err("[!]", Style::new().yellow().bold()),
                    old.cpv
                ),
            );
        }
        if let Err(e) = post_runner.run_pkg_merge_hook(
            record,
            repo_root,
            &action.use_state,
            rmerge_ebuild::EbuildPhase::Postinst,
            "source",
            &replacing_vers,
            &build_dirs.image,
            &env_bz2,
            Some(&build_dirs),
            &hooks,
        ) {
            emit_line(
                exec_ui.multi,
                opts.quiet,
                &format!(
                    "  {} pkg_postinst {}: {e}",
                    style_err("[!]", Style::new().yellow().bold()),
                    record.cpv
                ),
            );
        }
        rep
    };

    if !opts.keep_work {
        let _ = build_dirs.cleanup();
    }

    Ok(((report.protected_configs, report.preserved_libs), false))
}

fn extract_url_host(url: &str) -> Option<String> {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))?;
    let host = rest.split('/').next()?;
    (!host.is_empty()).then(|| host.to_ascii_lowercase())
}

#[allow(clippy::too_many_arguments)]
fn fetch_binpkg_only(
    job_idx: usize,
    action: &PlannedAction,
    record: &rmerge_repo::EbuildRecord,
    config: &PortageConfig,
    binhost: &BinHostIndex,
    dead_binhosts: &Mutex<FxHashSet<String>>,
    opts: &ExecuteOptions,
    exec_ui: &ExecUi<'_>,
) -> Option<PathBuf> {
    let cpv_str = action.cpv.to_string();
    let local_only = (opts.usepkg || opts.usepkgonly) && !opts.getbinpkg && !opts.getbinpkgonly;
    let candidates = binhost.find_all_matching_opts(
        &action.cpv,
        Some(&action.slot),
        &action.use_state.enabled,
        &action.iuse,
        opts.binpkg_respect_use,
        local_only,
    );
    let force_sig = config.has_feature("getbinpkg-force-signature");
    let global_req_sig = config.has_feature("binpkg-request-signature") || force_sig;

    for entry in candidates {
        let rel_path = entry.default_rel_path();
        let binrepo = config.binrepos.get(entry.binrepo.as_str());

        // Prefer existing local archive (`binrepo.location` or `${PKGDIR}`), zero network!
        let mut local_pkg = entry.local_file.clone().filter(|p| p.is_file());
        if local_pkg.is_none() {
            if let Some(loc) = binrepo.and_then(|b| b.location.as_ref()) {
                let p = loc.join(&rel_path);
                if p.is_file() {
                    local_pkg = Some(p);
                }
            }
            if local_pkg.is_none() {
                let p = config.pkgdir.join(&rel_path);
                if p.is_file() {
                    local_pkg = Some(p);
                }
            }
        }

        // Download from binrepo's configured `sync_uris` in exact order, keeping the bottom bar pinned.
        if local_pkg.is_none() {
            if local_only {
                continue;
            }
            let mut base_uris: Vec<String> = Vec::new();
            if let Some(b) = binrepo {
                base_uris.extend(b.sync_uris.iter().cloned());
            }
            if let Some(u) = &entry.uri
                && !base_uris.contains(u)
            {
                base_uris.push(u.clone());
            }

            // Write to `binrepo.location` if writable, otherwise `${PKGDIR}`.
            let target_path = binrepo
                .and_then(|b| b.location.as_ref())
                .filter(|loc| fs::create_dir_all(loc).is_ok())
                .map_or_else(|| config.pkgdir.join(&rel_path), |loc| loc.join(&rel_path));

            for base in &base_uris {
                if !(base.starts_with("https://") || base.starts_with("http://")) {
                    continue;
                }
                let host = extract_url_host(base);
                if let Some(h) = &host
                    && dead_binhosts.lock().is_ok_and(|g| g.contains(h))
                {
                    continue;
                }
                let url = format!(
                    "{}/{}",
                    base.trim_end_matches('/'),
                    rel_path.trim_start_matches('/')
                );
                exec_ui.tracker.set(
                    job_idx,
                    &cpv_str,
                    exec_ui.t.fetching_binpkg().to_owned(),
                    exec_ui.overall_pb,
                    exec_ui.t,
                );
                let res = fetch_url_to_file_in(
                    &url,
                    &target_path,
                    &opts.download,
                    exec_ui.multi,
                    Some(exec_ui.overall_pb),
                );
                match res {
                    Ok(_) => {
                        local_pkg = Some(target_path.clone());
                        break;
                    }
                    Err(e) => {
                        let reason = match &e {
                            rmerge_fetch::FetchError::DownloadFailed { reason, .. } => {
                                reason.clone()
                            }
                            other => other.to_string(),
                        };
                        if !reason.contains("http status: 404")
                            && !reason.contains("http status: 410")
                            && let Some(h) = host
                            && let Ok(mut g) = dead_binhosts.lock()
                        {
                            g.insert(h);
                        }
                        emit_line(
                            exec_ui.multi,
                            opts.quiet,
                            &format!(
                                "  {} binpkg {url}: {reason}",
                                style_err("[!]", Style::new().yellow().bold())
                            ),
                        );
                    }
                }
            }
        }

        let Some(pkg_path) = local_pkg else {
            continue;
        };

        // Verify binpkg checksum (SIZE / BLAKE2B / SHA512 / MD5) against Packages index.
        if let Ok(digests) = compute_file_digests(&pkg_path) {
            let bad = (entry.size > 0 && digests.size != entry.size)
                || entry
                    .blake2b
                    .as_deref()
                    .is_some_and(|e| !digests.blake2b.eq_ignore_ascii_case(e))
                || entry
                    .sha512
                    .as_deref()
                    .is_some_and(|e| !digests.sha512.eq_ignore_ascii_case(e))
                || entry
                    .md5
                    .as_deref()
                    .is_some_and(|e| !digests.md5.eq_ignore_ascii_case(e));
            if bad {
                emit_line(
                    exec_ui.multi,
                    opts.quiet,
                    &format!(
                        "  {} binpkg checksum mismatch: {}",
                        style_err("[!]", Style::new().yellow().bold()),
                        pkg_path.display()
                    ),
                );
                let _ = fs::remove_file(&pkg_path);
                continue;
            }
        }

        // OpenPGP signature verification for GPKG when enabled on binrepo or FEATURES.
        let need_sig = entry.binrepo != "local"
            && (binrepo.is_some_and(|b| b.verify_signature) || global_req_sig)
            && !config.is_feature_disabled("binpkg-request-signature");
        if need_sig && pkg_path.to_string_lossy().ends_with(".gpkg.tar") {
            match verify_gpkg_signature(&pkg_path, &config.binpkg_gpg_dir()) {
                SignatureStatus::Verified => {}
                SignatureStatus::Invalid(msg) => {
                    emit_line(
                        exec_ui.multi,
                        opts.quiet,
                        &format!(
                            "  {} binpkg GPG signature INVALID for {}: {msg}",
                            style_err("[!]", Style::new().yellow().bold()),
                            record.cpv
                        ),
                    );
                    let _ = fs::remove_file(&pkg_path);
                    continue;
                }
                SignatureStatus::Unsigned => {
                    if force_sig {
                        emit_line(
                            exec_ui.multi,
                            opts.quiet,
                            &format!(
                                "  {} binpkg {} is unsigned (getbinpkg-force-signature)",
                                style_err("[!]", Style::new().yellow().bold()),
                                record.cpv
                            ),
                        );
                        continue;
                    }
                }
                SignatureStatus::KeyringUnavailable(msg) => {
                    if force_sig {
                        emit_line(
                            exec_ui.multi,
                            opts.quiet,
                            &format!(
                                "  {} binpkg GPG keyring unavailable: {msg}",
                                style_err("[!]", Style::new().yellow().bold())
                            ),
                        );
                        continue;
                    }
                }
            }
        }

        return Some(pkg_path);
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn try_install_binpkg(
    job_idx: usize,
    action: &PlannedAction,
    record: &rmerge_repo::EbuildRecord,
    repo_root: &std::path::Path,
    config: &PortageConfig,
    binhost: &BinHostIndex,
    dead_binhosts: &Mutex<FxHashSet<String>>,
    merge_vdb: &Mutex<Vdb>,
    opts: &ExecuteOptions,
    exec_ui: &ExecUi<'_>,
) -> Result<Option<MergeNotices>, EngineError> {
    let Some(local_pkg) = fetch_binpkg_only(
        job_idx,
        action,
        record,
        config,
        binhost,
        dead_binhosts,
        opts,
        exec_ui,
    ) else {
        return Ok(None);
    };

    let unpack_base = config
        .tmpdir
        .join("portage")
        .join(record.cpv.category.as_str())
        .join(format!("{}-binpkg", record.cpv.pf()));
    let _ = fs::remove_dir_all(&unpack_base);
    if unpack_binpkg_image(&local_pkg, &unpack_base).is_err() {
        let _ = fs::remove_dir_all(&unpack_base);
        return Ok(None);
    }

    // GPKG unpacks into `<dir>/image/...`, while XPAK unpacks directly at `<dir>/...`.
    let image_root = if unpack_base.join("image").is_dir() {
        unpack_base.join("image")
    } else {
        unpack_base.clone()
    };
    let env_bz2 = read_binpkg_metadata(&local_pkg)
        .ok()
        .and_then(|h| h.metadata.get("environment.bz2").cloned())
        .unwrap_or_default();

    exec_ui.tracker.set(
        job_idx,
        &action.cpv.to_string(),
        exec_ui.t.merging().to_owned(),
        exec_ui.overall_pb,
        exec_ui.t,
    );
    let ebuild_path = record.ebuild_path(repo_root);
    let report = {
        let mut vdb_guard = merge_vdb.lock().expect("vdb mutex poisoned");
        let replacing_pkg = action
            .replacing
            .as_ref()
            .and_then(|old_cpv| vdb_guard.get_cpv(old_cpv))
            .cloned();
        let replacing_snap = replacing_pkg
            .as_ref()
            .map(rmerge_ebuild::VdbHookSnapshot::capture);
        let replacing_vers = replacing_pkg
            .as_ref()
            .map(|old| old.cpv.version.to_string())
            .unwrap_or_default();
        let new_pvr = record.cpv.version.to_string();
        let bin_hooks = BuildHooks::default();

        let hook_runner = EbuildRunner::new(config, &vdb_guard);
        hook_runner.run_pkg_merge_hook(
            record,
            repo_root,
            &action.use_state,
            rmerge_ebuild::EbuildPhase::Preinst,
            "binary",
            &replacing_vers,
            &image_root,
            &env_bz2,
            None,
            &bin_hooks,
        )?;
        if let (Some(old), Some(snap)) = (&replacing_pkg, &replacing_snap)
            && let Err(e) = hook_runner.run_vdb_unmerge_hook_with_snapshot(
                old,
                snap,
                rmerge_ebuild::EbuildPhase::Prerm,
                &new_pvr,
                &bin_hooks,
            )
        {
            emit_line(
                exec_ui.multi,
                opts.quiet,
                &format!(
                    "  {} pkg_prerm {}: {e}",
                    style_err("[!]", Style::new().yellow().bold()),
                    old.cpv
                ),
            );
        }

        let rep = merge_image(
            &image_root,
            record,
            Some(&ebuild_path),
            &action.use_state,
            &env_bz2,
            replacing_pkg.as_ref(),
            config,
            &vdb_guard,
        )?;
        *vdb_guard = Vdb::load(&config.paths.vdb_dir())?;

        let post_runner = EbuildRunner::new(config, &vdb_guard);
        if let (Some(old), Some(snap)) = (&replacing_pkg, &replacing_snap)
            && let Err(e) = post_runner.run_vdb_unmerge_hook_with_snapshot(
                old,
                snap,
                rmerge_ebuild::EbuildPhase::Postrm,
                &new_pvr,
                &bin_hooks,
            )
        {
            emit_line(
                exec_ui.multi,
                opts.quiet,
                &format!(
                    "  {} pkg_postrm {}: {e}",
                    style_err("[!]", Style::new().yellow().bold()),
                    old.cpv
                ),
            );
        }
        if let Err(e) = post_runner.run_pkg_merge_hook(
            record,
            repo_root,
            &action.use_state,
            rmerge_ebuild::EbuildPhase::Postinst,
            "binary",
            &replacing_vers,
            &image_root,
            &env_bz2,
            None,
            &bin_hooks,
        ) {
            emit_line(
                exec_ui.multi,
                opts.quiet,
                &format!(
                    "  {} pkg_postinst {}: {e}",
                    style_err("[!]", Style::new().yellow().bold()),
                    record.cpv
                ),
            );
        }
        rep
    };

    let _ = fs::remove_dir_all(&unpack_base);
    Ok(Some((report.protected_configs, report.preserved_libs)))
}

fn collect_plan_distfiles(
    plan: &MergePlan,
    index: &RepoIndex,
    fetch_all_uri: bool,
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
            if fetch_all_uri {
                collect_all_src_uris(&src_ast, &mut active_uris);
            } else {
                flatten_active_items(
                    &src_ast,
                    |f| action.use_state.is_enabled(f),
                    &mut active_uris,
                );
            }
            let manifest = fs::read_to_string(record.manifest_path(repo_root))
                .ok()
                .and_then(|s| Manifest::parse(&s).ok());
            let (mirror_restricted, primary_uri) =
                eval_restrict_flags(&record.meta.restrict, |f| action.use_state.is_enabled(f));
            let tasks = build_distfile_tasks_with_restrict(
                &active_uris,
                manifest.as_ref(),
                mirror_restricted,
                primary_uri,
            );
            for task in tasks {
                names.push(task.filename.clone());
                if (fetch_all_uri || !action.is_binpkg)
                    && !all_tasks.iter().any(|t| t.filename == task.filename)
                {
                    all_tasks.push(task);
                }
            }
        }
        per_action.push(names);
    }

    Ok((all_tasks, per_action))
}

fn collect_all_src_uris<'a>(
    nodes: &'a [rmerge_pms::dep::DepNode<rmerge_pms::SrcUriEntry>],
    out: &mut Vec<&'a rmerge_pms::SrcUriEntry>,
) {
    for n in nodes {
        match n {
            rmerge_pms::dep::DepNode::Item(item) => out.push(item),
            rmerge_pms::dep::DepNode::AllOf(c)
            | rmerge_pms::dep::DepNode::AnyOf(c)
            | rmerge_pms::dep::DepNode::ExactlyOne(c)
            | rmerge_pms::dep::DepNode::AtMostOne(c)
            | rmerge_pms::dep::DepNode::UseCond { children: c, .. } => {
                collect_all_src_uris(c, out);
            }
        }
    }
}

/// Extracts active `mirror` / `primaryuri` tokens from `RESTRICT` (honoring USE conditionals).
fn eval_restrict_flags<F>(restrict: &str, use_enabled: F) -> (bool, bool)
where
    F: Fn(&str) -> bool + Copy,
{
    if restrict.trim().is_empty() {
        return (false, false);
    }
    if let Ok(ast) = parse_req_use(restrict) {
        let mut active = Vec::new();
        flatten_active_items(&ast, use_enabled, &mut active);
        let mirror = active.iter().any(|t| !t.negated && t.flag == "mirror");
        let primaryuri = active.iter().any(|t| !t.negated && t.flag == "primaryuri");
        return (mirror, primaryuri);
    }
    let mirror = restrict.split_whitespace().any(|t| t == "mirror");
    let primaryuri = restrict.split_whitespace().any(|t| t == "primaryuri");
    (mirror, primaryuri)
}

fn read_load_average_1m() -> Option<f64> {
    let raw = fs::read_to_string("/proc/loadavg").ok()?;
    raw.split_whitespace().next()?.parse::<f64>().ok()
}
