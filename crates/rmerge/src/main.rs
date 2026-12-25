mod engine;
mod i18n;
mod ui;

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Instant;

use clap::{Parser, Subcommand};
use rmerge_config::{PortageConfig, PortagePaths};
use rmerge_ebuild::{
    BuildHooks, EbuildPhase, EbuildRunner, IpcClient, SandboxPolicy, VdbHookSnapshot,
    apply_sandbox_and_exec,
};
use rmerge_fetch::{
    BinHostSyncStatus, DownloadOptions, SyncOptions, sync_binhost_indexes, sync_repositories,
};
use rmerge_merge::unmerge_package;
use rmerge_pms::{Atom, Version};
use rmerge_repo::{RepoIndex, Vdb, WorldFile};
use rmerge_solver::{
    DepcleanOptions, SolveOptions, SolverError, compute_depclean_targets_with_opts,
    compute_depclean_with_opts, parse_user_target, resolve,
};

use crate::engine::{ExecuteOptions, execute_plan};
use crate::i18n::{Lang, Text};

/// High-performance, Portage-compatible Gentoo package manager.
#[derive(Debug, Parser)]
#[command(
    name = "rmerge",
    version,
    about = "Fast, Portage-compatible Gentoo package manager"
)]
struct Cli {
    /// UI language override (`en` or `zh`)
    #[arg(long, global = true, env = "RMERGE_LANG")]
    lang: Option<String>,

    /// Target system root directory (`ROOT`)
    #[arg(long, global = true, default_value = "/", env = "ROOT")]
    root: PathBuf,

    /// Configuration root directory (`PORTAGE_CONFIGROOT`)
    #[arg(long, global = true, default_value = "/", env = "PORTAGE_CONFIGROOT")]
    config_root: PathBuf,

    // --- Emerge-compatible flags ---
    /// Ask for confirmation before proceeding
    #[arg(short = 'a', long, global = true)]
    ask: bool,

    /// Display merge plan without making changes
    #[arg(short = 'p', long, global = true)]
    pretend: bool,

    /// Show detailed USE flags and version transitions
    #[arg(short = 'v', long, global = true)]
    verbose: bool,

    /// Suppress non-essential progress output
    #[arg(short = 'q', long, global = true)]
    quiet: bool,

    /// Display dependency tree view (`-t`)
    #[arg(short = 't', long)]
    tree: bool,

    /// Update target packages to the newest acceptable versions
    #[arg(short = 'u', long)]
    update: bool,

    /// Traverse the entire dependency tree of target packages
    #[arg(short = 'D', long)]
    deep: bool,

    /// Rebuild packages whose declared IUSE or effective USE flags changed
    #[arg(short = 'N', long)]
    newuse: bool,

    /// Rebuild packages whose effective USE flags changed
    #[arg(short = 'U', long = "changed-use")]
    changed_use: bool,

    /// Do not add targets to `/var/lib/portage/world`
    #[arg(short = '1', long)]
    oneshot: bool,

    /// Control adding targets to `@world` (`--select[=y|n]` / `-w`)
    #[arg(short = 'w', long, num_args = 0..=1, default_missing_value = "y")]
    select: Option<String>,

    /// Remove atoms from `@world` without unmerging (or control deselection on `-c`/`-C`: `--deselect[=y|n]`)
    #[arg(long, num_args = 0..=1, default_missing_value = "y", global = true)]
    deselect: Option<String>,

    /// Skip already-installed targets without rebuilding (still records in `@world` unless `-1`)
    #[arg(short = 'n', long)]
    noreplace: bool,

    /// Include build-time dependencies (`--with-bdeps[=y|n]`)
    #[arg(long = "with-bdeps", num_args = 0..=1, default_missing_value = "y", global = true)]
    with_bdeps: Option<String>,

    /// Ignore installed packages and recalculate entire tree
    #[arg(short = 'e', long = "emptytree")]
    empty_tree: bool,

    /// Do not resolve dependencies of targets
    #[arg(short = 'O', long)]
    nodeps: bool,

    /// Merge only dependencies, not target packages themselves
    #[arg(short = 'o', long)]
    onlydeps: bool,

    /// Download distfiles/binpkgs only without building or merging (`-f`)
    #[arg(short = 'f', long)]
    fetchonly: bool,

    /// Download ALL distfiles in `SRC_URI` regardless of USE flags (`-F`)
    #[arg(short = 'F', long = "fetch-all-uri")]
    fetch_all_uri: bool,

    /// Build GLEP 78 binary packages (`.gpkg.tar`) alongside merging
    #[arg(short = 'b', long)]
    buildpkg: bool,

    /// Build binary packages ONLY without merging to `${ROOT}` (`-B`)
    #[arg(short = 'B', long = "buildpkgonly")]
    buildpkgonly: bool,

    /// Prefer local binary packages from `${PKGDIR}` / binhost cache (`-k`)
    #[arg(short = 'k', long)]
    usepkg: bool,

    /// Install ONLY from local binary packages; fail if any is missing (`-K`)
    #[arg(short = 'K', long)]
    usepkgonly: bool,

    /// Prefer binary packages from configured binhosts (`-g`)
    #[arg(short = 'g', long)]
    getbinpkg: bool,

    /// Install ONLY from binary packages (local or remote binhost); never compile (`-G`)
    #[arg(short = 'G', long)]
    getbinpkgonly: bool,

    /// Require binary package USE flags to match effective USE (`--binpkg-respect-use[=y|n]`)
    #[arg(long = "binpkg-respect-use", num_args = 0..=1, default_missing_value = "y")]
    binpkg_respect_use: Option<String>,

    /// Exclude matching atoms from merge, update, or depclean (`--exclude`)
    #[arg(long = "exclude", global = true)]
    exclude: Vec<String>,

    /// Exclude matching atoms from local `--usepkg` binary installation
    #[arg(long = "usepkg-exclude")]
    usepkg_exclude: Vec<String>,

    /// Exclude matching atoms from remote `--getbinpkg` binary installation
    #[arg(long = "getbinpkg-exclude")]
    getbinpkg_exclude: Vec<String>,

    /// Continue building unaffected packages if a build fails (`--keep-going[=y|n]`)
    #[arg(long = "keep-going", num_args = 0..=1, default_missing_value = "y")]
    keep_going: Option<String>,

    /// Suppress verbose build output (`--quiet-build[=y|n]`)
    #[arg(long = "quiet-build", num_args = 0..=1, default_missing_value = "y")]
    quiet_build: Option<String>,

    /// Refresh configured remote binhost `Packages` indexes (`--sync-binhosts`)
    #[arg(long = "sync-binhosts")]
    sync_binhosts: bool,

    /// Maximum parallel package builds (`-j [N]`; bare `-j` uses all CPUs)
    #[arg(short = 'j', long, num_args = 0..=1, default_missing_value = "0")]
    jobs: Option<usize>,

    /// Throttle launching parallel builds above this 1-min load average (`-l`)
    #[arg(short = 'l', long = "load-average")]
    load_average: Option<f64>,

    /// Maximum concurrent distfile downloads or repository sync workers
    #[arg(long = "fetch-jobs")]
    fetch_jobs: Option<usize>,

    /// Parallel HTTP Range download threads per large file
    #[arg(long = "download-threads", default_value_t = 4)]
    download_threads: usize,

    /// Per-repository sync timeout in seconds
    #[arg(long = "sync-timeout", default_value_t = 300)]
    sync_timeout: u64,

    /// Search package names (`-s`)
    #[arg(short = 's', long)]
    search: bool,

    /// Search package names and descriptions (`-S`)
    #[arg(short = 'S', long = "searchdesc")]
    searchdesc: bool,

    /// Unmerge specified packages (`-C`)
    #[arg(short = 'C', long)]
    unmerge: bool,

    /// Clean unused packages not reachable from `@world` or `@system` (`-c`)
    #[arg(short = 'c', long)]
    depclean: bool,

    /// Synchronize configured repositories (`--sync`)
    #[arg(long)]
    sync: bool,

    /// Display system and Portage configuration (`--info`)
    #[arg(long)]
    info: bool,

    #[command(subcommand)]
    command: Option<Commands>,

    /// Package atoms or sets (e.g. `@world`, `sys-apps/ripgrep`, `ripgrep`)
    targets: Vec<String>,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Search repositories for packages
    Search {
        /// Also search package descriptions
        #[arg(short = 'd', long)]
        desc: bool,
        /// Search query substring
        query: String,
    },
    /// Show Portage & rmerge environment information
    Info,
    /// Synchronize ebuild repositories and refresh metadata cache
    Sync {
        /// Optional single repository name
        repo: Option<String>,
    },
    /// Rebuild binary metadata index cache (`/var/cache/rmerge/index.rkyv`)
    Cache,
    /// Remove unused packages unreachable from `@world` / `@system`, or safely clean specific atoms
    Depclean {
        /// Optional package atoms to safely depclean (omit for full system depclean)
        targets: Vec<String>,
    },
    /// Internal ebuild IPC helper entrypoint
    #[command(name = "__helper", hide = true)]
    Helper {
        #[command(subcommand)]
        cmd: HelperCmd,
    },
    /// Internal safe Landlock + namespace sandbox wrapper
    #[command(name = "__sandbox-exec", hide = true)]
    SandboxExec {
        #[arg(long)]
        net_isolate: bool,
        #[arg(long)]
        rw: Vec<PathBuf>,
        #[arg(last = true, required = true)]
        argv: Vec<String>,
    },
}

#[derive(Debug, Subcommand)]
enum HelperCmd {
    HasVersion {
        #[arg(long = "root-mode", default_value = "r")]
        root_mode: String,
        #[arg(allow_hyphen_values = true)]
        atom: String,
    },
    BestVersion {
        #[arg(long = "root-mode", default_value = "r")]
        root_mode: String,
        #[arg(allow_hyphen_values = true)]
        atom: String,
    },
    VerTest {
        #[arg(allow_hyphen_values = true)]
        v1: String,
        #[arg(allow_hyphen_values = true)]
        op: String,
        #[arg(allow_hyphen_values = true)]
        v2: String,
    },
}

fn main() -> ExitCode {
    let cli = Cli::parse();

    // Fast-path internal entrypoints (zero config/index loading overhead).
    if let Some(Commands::Helper { cmd }) = &cli.command {
        return run_helper(cmd);
    }
    if let Some(Commands::SandboxExec {
        net_isolate,
        rw,
        argv,
    }) = &cli.command
    {
        let policy = SandboxPolicy {
            rw_paths: rw.clone(),
            isolate_network: *net_isolate,
        };
        let (prog, rest) = (&argv[0], &argv[1..]);
        if let Err(e) = apply_sandbox_and_exec(&policy, prog, rest) {
            eprintln!("rmerge sandbox: {e}");
            return ExitCode::FAILURE;
        }
        return ExitCode::SUCCESS;
    }

    let t = Text::new(Lang::detect(cli.lang.as_deref()));
    match run_cli(&cli, t) {
        Ok(code) => code,
        Err(msg) => {
            ui::print_error(t, &msg);
            ExitCode::FAILURE
        }
    }
}

fn run_cli(cli: &Cli, t: Text) -> Result<ExitCode, String> {
    let paths = PortagePaths::new(&cli.root, &cli.config_root);
    let config = PortageConfig::load(paths).map_err(|e| e.to_string())?;

    // Handle subcommands and mode flags cleanly.
    if let Some(cmd) = &cli.command {
        return match cmd {
            Commands::Sync { repo } => run_sync(
                &config,
                repo.as_deref(),
                cli.fetch_jobs.unwrap_or(4),
                cli.sync_timeout,
                cli.quiet,
                t,
            ),
            Commands::Cache => run_cache_rebuild(&config, t),
            Commands::Info => {
                let index = RepoIndex::load_or_build(&config).map_err(|e| e.to_string())?;
                let vdb = Vdb::load(&config.paths.vdb_dir()).map_err(|e| e.to_string())?;
                ui::print_info(&config, &index, &vdb, t);
                Ok(ExitCode::SUCCESS)
            }
            Commands::Search { desc, query } => {
                let index = RepoIndex::load_or_build(&config).map_err(|e| e.to_string())?;
                let vdb = Vdb::load(&config.paths.vdb_dir()).map_err(|e| e.to_string())?;
                let hits = index.search(query, *desc);
                ui::print_search_results(&hits, &vdb, t);
                Ok(ExitCode::SUCCESS)
            }
            Commands::Depclean { targets } => run_depclean(&config, targets, cli, t),
            Commands::Helper { .. } | Commands::SandboxExec { .. } => unreachable!(),
        };
    }

    if cli.sync {
        return run_sync(
            &config,
            None,
            cli.fetch_jobs.unwrap_or(4),
            cli.sync_timeout,
            cli.quiet,
            t,
        );
    }
    if cli.sync_binhosts {
        let default_fetch = if config.has_feature("parallel-fetch") {
            4
        } else {
            1
        };
        let dl_opts = DownloadOptions {
            concurrent_files: cli.fetch_jobs.unwrap_or(default_fetch).max(1),
            threads_per_file: cli.download_threads.max(1),
            show_progress: !cli.quiet,
            ..DownloadOptions::default()
        };
        let reports = sync_binhost_indexes(&config, &dl_opts, false);
        ui::print_binhost_sync_reports(&reports, t);
        return Ok(ExitCode::SUCCESS);
    }
    if cli.info {
        let index = RepoIndex::load_or_build(&config).map_err(|e| e.to_string())?;
        let vdb = Vdb::load(&config.paths.vdb_dir()).map_err(|e| e.to_string())?;
        ui::print_info(&config, &index, &vdb, t);
        return Ok(ExitCode::SUCCESS);
    }
    if cli.search || cli.searchdesc {
        let query = cli.targets.join(" ");
        if query.is_empty() {
            return Err(t.pick("missing search query", "缺少搜索关键词").to_owned());
        }
        let index = RepoIndex::load_or_build(&config).map_err(|e| e.to_string())?;
        let vdb = Vdb::load(&config.paths.vdb_dir()).map_err(|e| e.to_string())?;
        let hits = index.search(&query, cli.searchdesc);
        ui::print_search_results(&hits, &vdb, t);
        return Ok(ExitCode::SUCCESS);
    }
    if cli.depclean {
        return run_depclean(&config, &cli.targets, cli, t);
    }
    if cli.unmerge {
        return run_unmerge(&config, &cli.targets, cli, t);
    }
    if parse_yn(cli.deselect.as_deref()) == Some(true) {
        return run_deselect(&config, &cli.targets, cli.pretend, cli.ask, t);
    }

    if cli.targets.is_empty() {
        return Err(t
            .pick(
                "no target packages specified (try --help, --info, -s <query>, or -pv <atom>)",
                "未指定目标软件包（可尝试 --help、--info、-s <关键词> 或 -pv <包名>）",
            )
            .to_owned());
    }

    // Standard merge/pretend workflow
    let t0 = Instant::now();
    let index = RepoIndex::load_or_build(&config).map_err(|e| e.to_string())?;
    let mut vdb = Vdb::load(&config.paths.vdb_dir()).map_err(|e| e.to_string())?;
    let load_ms = t0.elapsed().as_secs_f64() * 1000.0;
    if cli.verbose && !cli.quiet {
        println!(
            "  {}",
            t.format_index_stats(index.len(), index.package_count(), vdb.len(), load_ms)
        );
    }

    // Merge CLI flags with `EMERGE_DEFAULT_OPTS` from `/etc/portage/make.conf`.
    let defaults = &config.emerge_defaults;
    let effective_ask = cli.ask || defaults.ask;
    let effective_verbose = cli.verbose || defaults.verbose;
    let effective_with_bdeps = parse_yn(cli.with_bdeps.as_deref()).unwrap_or(defaults.with_bdeps);
    let effective_usepkgonly = cli.usepkgonly || defaults.usepkgonly;
    let effective_usepkg = cli.usepkg || defaults.usepkg || effective_usepkgonly;
    let effective_getbinpkgonly = cli.getbinpkgonly || defaults.getbinpkgonly;
    let effective_getbinpkg = cli.getbinpkg
        || defaults.getbinpkg
        || effective_getbinpkgonly
        || config.has_feature("getbinpkg");
    let effective_binpkg_respect_use = parse_yn(cli.binpkg_respect_use.as_deref())
        .or(defaults.binpkg_respect_use)
        .unwrap_or(true);
    let effective_buildpkg = cli.buildpkg || defaults.buildpkg || config.has_feature("buildpkg");
    let effective_keep_going = parse_yn(cli.keep_going.as_deref()).unwrap_or(defaults.keep_going);
    let effective_quiet_build =
        parse_yn(cli.quiet_build.as_deref()).unwrap_or(defaults.quiet_build);
    let effective_jobs = match cli.jobs.or(defaults.jobs) {
        Some(0) => std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get),
        Some(n) => n.max(1),
        None => 1,
    };
    let effective_load = cli.load_average.or(defaults.load_average);
    let default_fetch = if config.has_feature("parallel-fetch") {
        4
    } else {
        1
    };

    let download_opts = DownloadOptions {
        concurrent_files: cli.fetch_jobs.unwrap_or(default_fetch).max(1),
        threads_per_file: cli.download_threads.max(1),
        show_progress: !cli.quiet,
        ..DownloadOptions::default()
    };

    if effective_getbinpkg && !cli.pretend {
        let reports = sync_binhost_indexes(&config, &download_opts, true);
        if !cli.quiet {
            for r in &reports {
                if let BinHostSyncStatus::Failed(err) = &r.status {
                    ui::print_warn(&format!("binhost {} ({}): {err}", r.repo, r.uri));
                }
            }
        }
    }

    let targets = expand_cli_targets(&cli.targets, &config, &index, &vdb)?;
    let parse_atom_list = |raws: &[String]| -> Result<Vec<Atom>, String> {
        raws.iter()
            .map(|s| {
                s.parse::<Atom>()
                    .map_err(|_| format!("invalid exclusion atom: {s}"))
            })
            .collect()
    };
    let solve_opts = SolveOptions {
        update: cli.update,
        deep: cli.deep,
        newuse: cli.newuse,
        changed_use: cli.changed_use,
        with_bdeps: effective_with_bdeps,
        empty_tree: cli.empty_tree,
        nodeps: cli.nodeps,
        onlydeps: cli.onlydeps,
        noreplace: cli.noreplace,
        usepkg: effective_usepkg,
        usepkgonly: effective_usepkgonly,
        getbinpkg: effective_getbinpkg,
        getbinpkgonly: effective_getbinpkgonly,
        binpkg_respect_use: effective_binpkg_respect_use,
        exclude: parse_atom_list(&cli.exclude)?,
        usepkg_exclude: parse_atom_list(&cli.usepkg_exclude)?,
        getbinpkg_exclude: parse_atom_list(&cli.getbinpkg_exclude)?,
    };

    let t_solve = Instant::now();
    let plan = match resolve(&targets, &config, &index, &vdb, &solve_opts) {
        Ok(p) => p,
        Err(SolverError::AllMasked { atom, suggestions }) => {
            ui::print_unmask_suggestions(&suggestions, t);
            return Err(format!("all versions masked/unkeyworded for {atom}"));
        }
        Err(SolverError::Conflict(report)) => {
            ui::print_conflict_report(&report, t);
            return Ok(ExitCode::FAILURE);
        }
        Err(e) => return Err(e.to_string()),
    };
    let solve_ms = t_solve.elapsed().as_secs_f64() * 1000.0;

    ui::print_merge_plan(&plan, solve_ms, effective_verbose, cli.tree, t);

    let effective_oneshot = match parse_yn(cli.select.as_deref()) {
        Some(true) => false,
        Some(false) => true,
        None => cli.oneshot || cli.targets.iter().any(|s| s.starts_with('@')),
    };

    if cli.pretend {
        return Ok(ExitCode::SUCCESS);
    }
    if plan.actions.is_empty() {
        // Per Portage `-n`/`--noreplace` & `--select`: still record already-installed explicit targets in `@world`.
        if !effective_oneshot && !cli.buildpkgonly && !cli.fetchonly && !cli.fetch_all_uri {
            let world_path = config.paths.world_file();
            let mut world = WorldFile::load(&world_path).map_err(|e| e.to_string())?;
            let mut modified = false;
            for atom in &targets {
                if !atom.is_blocker()
                    && !vdb.find_matching(atom).is_empty()
                    && world.add(atom.key().to_string())
                {
                    modified = true;
                }
            }
            if modified {
                world.save(&world_path).map_err(|e| e.to_string())?;
            }
        }
        return Ok(ExitCode::SUCCESS);
    }
    if effective_ask && !ui::prompt_confirm(t) {
        println!("{}", t.cancelled());
        return Ok(ExitCode::SUCCESS);
    }

    let exec_opts = ExecuteOptions {
        jobs: effective_jobs,
        load_average: effective_load,
        download: download_opts,
        fetchonly: cli.fetchonly,
        fetch_all_uri: cli.fetch_all_uri,
        oneshot: effective_oneshot,
        usepkg: effective_usepkg,
        usepkgonly: effective_usepkgonly,
        getbinpkg: effective_getbinpkg,
        getbinpkgonly: effective_getbinpkgonly,
        binpkg_respect_use: effective_binpkg_respect_use,
        buildpkg: effective_buildpkg,
        buildpkgonly: cli.buildpkgonly,
        keep_going: effective_keep_going,
        run_tests: config.has_feature("test"),
        quiet: cli.quiet,
        quiet_build: cli.quiet || effective_quiet_build,
        keep_work: config.has_feature("keepwork"),
    };
    execute_plan(&plan, &targets, &config, &index, &mut vdb, &exec_opts, t)
        .map_err(|e| e.to_string())?;

    Ok(ExitCode::SUCCESS)
}

fn expand_cli_targets(
    raw_targets: &[String],
    config: &PortageConfig,
    index: &RepoIndex,
    vdb: &Vdb,
) -> Result<Vec<Atom>, String> {
    let mut out = Vec::new();
    for raw in raw_targets {
        match raw.as_str() {
            "@world" | "world" => {
                out.extend(config.system_atoms().iter().cloned());
                let world =
                    WorldFile::load(&config.paths.world_file()).map_err(|e| e.to_string())?;
                for line in &world.atoms {
                    if let Ok(a) = line.parse::<Atom>() {
                        out.push(a);
                    }
                }
            }
            "@selected" => {
                let world =
                    WorldFile::load(&config.paths.world_file()).map_err(|e| e.to_string())?;
                for line in &world.atoms {
                    if let Ok(a) = line.parse::<Atom>() {
                        out.push(a);
                    }
                }
            }
            "@system" | "system" => {
                out.extend(config.system_atoms().iter().cloned());
            }
            "@installed" => {
                for pkg in &vdb.packages {
                    let slotted = format!("{}:{}", pkg.cpv.key(), pkg.slot.slot);
                    if let Ok(a) = slotted.parse::<Atom>() {
                        out.push(a);
                    }
                }
            }
            other => {
                let atom = parse_user_target(other, index).map_err(|e| e.to_string())?;
                out.push(atom);
            }
        }
    }
    Ok(out)
}

fn run_sync(
    config: &PortageConfig,
    only: Option<&str>,
    concurrency: usize,
    timeout_secs: u64,
    quiet: bool,
    t: Text,
) -> Result<ExitCode, String> {
    if !quiet {
        ui::print_section(t.pick(
            "Syncing ebuild repositories (repos.conf)",
            "同步软件源仓库 (repos.conf)",
        ));
    }
    let sync_opts = SyncOptions {
        concurrency: concurrency.max(1),
        timeout_secs,
        quiet,
    };
    let synced = sync_repositories(config, only, &sync_opts).map_err(|e| e.to_string())?;
    if only.is_none() && !config.binrepos.is_empty() {
        if !quiet {
            ui::print_section(t.pick(
                "Syncing binhost indexes (binrepos.conf)",
                "同步二进制源索引 (binrepos.conf)",
            ));
        }
        let dl_opts = DownloadOptions {
            concurrent_files: concurrency.max(1),
            show_progress: !quiet,
            ..DownloadOptions::default()
        };
        let bin_reports = sync_binhost_indexes(config, &dl_opts, false);
        if !quiet {
            ui::print_binhost_sync_reports(&bin_reports, t);
        }
    }
    let t0 = Instant::now();
    let idx = RepoIndex::rebuild(config).map_err(|e| e.to_string())?;
    let summary = synced
        .iter()
        .map(|r| format!("{} ({:.0}ms)", r.repo, r.elapsed_ms))
        .collect::<Vec<_>>()
        .join(", ");
    println!();
    ui::print_ok(&t.format_sync_summary(&summary, idx.len(), t0.elapsed().as_secs_f64() * 1000.0));
    Ok(ExitCode::SUCCESS)
}

fn run_cache_rebuild(config: &PortageConfig, t: Text) -> Result<ExitCode, String> {
    let t0 = Instant::now();
    let idx = RepoIndex::rebuild(config).map_err(|e| e.to_string())?;
    ui::print_ok(&t.format_cache_rebuilt(
        idx.len(),
        idx.package_count(),
        t0.elapsed().as_secs_f64() * 1000.0,
    ));
    Ok(ExitCode::SUCCESS)
}

fn resolve_vdb_atom(raw: &str, vdb: &Vdb) -> Result<Atom, String> {
    if raw.contains('/') {
        return raw
            .parse::<Atom>()
            .map_err(|_| format!("invalid package atom: {raw}"));
    }
    let mut keys: Vec<String> = vdb
        .packages
        .iter()
        .filter(|p| p.cpv.package.as_str() == raw)
        .map(|p| p.cpv.key().to_string())
        .collect();
    keys.sort();
    keys.dedup();
    match keys.as_slice() {
        [] => Err(format!("no installed package matching '{raw}'")),
        [only] => only
            .parse::<Atom>()
            .map_err(|_| format!("invalid package atom: {only}")),
        many => Err(format!(
            "ambiguous package name '{raw}'; installed matches: {}",
            many.join(", ")
        )),
    }
}

fn parse_yn(val: Option<&str>) -> Option<bool> {
    val.map(|v| !matches!(v.to_ascii_lowercase().as_str(), "n" | "no" | "false" | "0"))
}

fn run_depclean(
    config: &PortageConfig,
    raw_targets: &[String],
    cli: &Cli,
    t: Text,
) -> Result<ExitCode, String> {
    let mut vdb = Vdb::load(&config.paths.vdb_dir()).map_err(|e| e.to_string())?;
    let world_path = config.paths.world_file();
    let mut world = WorldFile::load(&world_path).map_err(|e| e.to_string())?;

    let exclude: Result<Vec<Atom>, String> = cli
        .exclude
        .iter()
        .map(|s| {
            s.parse::<Atom>()
                .map_err(|_| format!("invalid exclusion atom: {s}"))
        })
        .collect();
    let dep_opts = DepcleanOptions {
        // Per Portage `--depclean`: `--with-bdeps` defaults to `y` during depclean unless `=n`.
        with_bdeps: parse_yn(cli.with_bdeps.as_deref()).unwrap_or(true),
        exclude: exclude?,
    };

    let targeted = !raw_targets.is_empty();
    let plan = if targeted {
        let mut atoms = Vec::with_capacity(raw_targets.len());
        for raw in raw_targets {
            atoms.push(resolve_vdb_atom(raw, &vdb)?);
        }
        compute_depclean_targets_with_opts(config, &vdb, &world, &atoms, &dep_opts)
    } else {
        compute_depclean_with_opts(config, &vdb, &world, &dep_opts)
    };
    ui::print_depclean(&plan, t);

    if cli.pretend || plan.removable.is_empty() {
        return Ok(ExitCode::SUCCESS);
    }
    let effective_ask = cli.ask || config.emerge_defaults.ask;
    if effective_ask && !ui::prompt_confirm(t) {
        println!("{}", t.cancelled());
        return Ok(ExitCode::SUCCESS);
    }

    let deselect = parse_yn(cli.deselect.as_deref()).unwrap_or(targeted);
    let mut world_changed = false;
    for cpv in &plan.removable {
        if let Some(pkg) = vdb.get_cpv(cpv).cloned() {
            let snap = VdbHookSnapshot::capture(&pkg);
            let pre_runner = EbuildRunner::new(config, &vdb);
            if let Err(e) = pre_runner.run_vdb_unmerge_hook_with_snapshot(
                &pkg,
                &snap,
                EbuildPhase::Prerm,
                "",
                &BuildHooks::default(),
            ) && !cli.quiet
            {
                ui::print_warn(&format!("pkg_prerm {}: {e}", pkg.cpv));
            }
            let report = unmerge_package(&pkg, config, &vdb).map_err(|e| e.to_string())?;
            let files = t.format_removed_files(report.removed_files);
            ui::print_removed(&report.cpv.to_string(), Some(&files));
            // Refresh in-memory VDB immediately so subsequent unmerges in the same depclean
            // batch do not falsely preserve shared libraries of already-removed dependents.
            vdb.packages.retain(|p| p.cpv != *cpv);
            let post_runner = EbuildRunner::new(config, &vdb);
            if let Err(e) = post_runner.run_vdb_unmerge_hook_with_snapshot(
                &pkg,
                &snap,
                EbuildPhase::Postrm,
                "",
                &BuildHooks::default(),
            ) && !cli.quiet
            {
                ui::print_warn(&format!("pkg_postrm {}: {e}", pkg.cpv));
            }
            if deselect && world.remove(&cpv.key()) {
                world_changed = true;
            }
        }
    }
    if world_changed {
        world.save(&world_path).map_err(|e| e.to_string())?;
    }
    Ok(ExitCode::SUCCESS)
}

fn run_deselect(
    config: &PortageConfig,
    raw_targets: &[String],
    pretend: bool,
    ask: bool,
    t: Text,
) -> Result<ExitCode, String> {
    if raw_targets.is_empty() {
        return Err(t
            .pick(
                "--deselect requires at least one package atom",
                "--deselect 需要至少指定一个软件包原子",
            )
            .to_owned());
    }
    let vdb = Vdb::load(&config.paths.vdb_dir()).map_err(|e| e.to_string())?;
    let world_path = config.paths.world_file();
    let mut world = WorldFile::load(&world_path).map_err(|e| e.to_string())?;

    let mut to_deselect = Vec::new();
    for raw in raw_targets {
        let key = if raw.contains('/') {
            raw.parse::<Atom>()
                .map(|a| a.key().to_string())
                .map_err(|_| format!("invalid package atom: {raw}"))?
        } else {
            resolve_vdb_atom(raw, &vdb)?.key().to_string()
        };
        if world.atoms.contains(&key) {
            to_deselect.push(key);
        }
    }
    if to_deselect.is_empty() {
        println!("{}", t.nothing_to_merge());
        return Ok(ExitCode::SUCCESS);
    }
    ui::print_section(t.pick("Deselecting from @world", "从 @world 移除记录"));
    for k in &to_deselect {
        ui::print_removed(k, None);
    }
    if pretend {
        return Ok(ExitCode::SUCCESS);
    }
    let effective_ask = ask || config.emerge_defaults.ask;
    if effective_ask && !ui::prompt_confirm(t) {
        println!("{}", t.cancelled());
        return Ok(ExitCode::SUCCESS);
    }
    for k in &to_deselect {
        world.remove(k);
    }
    world.save(&world_path).map_err(|e| e.to_string())?;
    Ok(ExitCode::SUCCESS)
}

fn run_unmerge(
    config: &PortageConfig,
    raw_targets: &[String],
    cli: &Cli,
    t: Text,
) -> Result<ExitCode, String> {
    let mut vdb = Vdb::load(&config.paths.vdb_dir()).map_err(|e| e.to_string())?;
    let mut to_remove = Vec::new();
    for raw in raw_targets {
        let atom = resolve_vdb_atom(raw, &vdb)?;
        for pkg in vdb.find_matching(&atom) {
            to_remove.push(pkg.cpv.clone());
        }
    }
    if to_remove.is_empty() {
        println!("{}", t.search_empty());
        return Ok(ExitCode::SUCCESS);
    }
    ui::print_section(t.unmerge_header());
    for cpv in &to_remove {
        ui::print_removed(&cpv.to_string(), None);
    }
    if cli.pretend {
        return Ok(ExitCode::SUCCESS);
    }
    let effective_ask = cli.ask || config.emerge_defaults.ask;
    if effective_ask && !ui::prompt_confirm(t) {
        println!("{}", t.cancelled());
        return Ok(ExitCode::SUCCESS);
    }

    let deselect = parse_yn(cli.deselect.as_deref()).unwrap_or(true);
    let world_path = config.paths.world_file();
    let mut world = WorldFile::load(&world_path).unwrap_or_default();
    let mut world_changed = false;

    for cpv in &to_remove {
        if let Some(pkg) = vdb.get_cpv(cpv).cloned() {
            let snap = VdbHookSnapshot::capture(&pkg);
            let pre_runner = EbuildRunner::new(config, &vdb);
            if let Err(e) = pre_runner.run_vdb_unmerge_hook_with_snapshot(
                &pkg,
                &snap,
                EbuildPhase::Prerm,
                "",
                &BuildHooks::default(),
            ) && !cli.quiet
            {
                ui::print_warn(&format!("pkg_prerm {}: {e}", pkg.cpv));
            }
            let report = unmerge_package(&pkg, config, &vdb).map_err(|e| e.to_string())?;
            let files = t.format_removed_files(report.removed_files);
            ui::print_removed(&report.cpv.to_string(), Some(&files));
            vdb.packages.retain(|p| p.cpv != *cpv);
            let post_runner = EbuildRunner::new(config, &vdb);
            if let Err(e) = post_runner.run_vdb_unmerge_hook_with_snapshot(
                &pkg,
                &snap,
                EbuildPhase::Postrm,
                "",
                &BuildHooks::default(),
            ) && !cli.quiet
            {
                ui::print_warn(&format!("pkg_postrm {}: {e}", pkg.cpv));
            }
            if deselect && world.remove(&cpv.key()) {
                world_changed = true;
            }
        }
    }
    if world_changed {
        let _ = world.save(&world_path);
    }
    Ok(ExitCode::SUCCESS)
}

fn run_helper(cmd: &HelperCmd) -> ExitCode {
    match cmd {
        HelperCmd::HasVersion { root_mode, atom } => {
            let Ok(sock) = std::env::var("RMERGE_IPC_SOCK") else {
                return ExitCode::FAILURE;
            };
            let prefix = if root_mode == "b" {
                "HAS_VERSION_BROOT"
            } else {
                "HAS_VERSION"
            };
            match IpcClient::query(PathBuf::from(sock).as_path(), &format!("{prefix} {atom}")) {
                Ok(resp) if resp == "OK 1" => ExitCode::SUCCESS,
                _ => ExitCode::FAILURE,
            }
        }
        HelperCmd::BestVersion { root_mode, atom } => {
            let Ok(sock) = std::env::var("RMERGE_IPC_SOCK") else {
                return ExitCode::FAILURE;
            };
            let prefix = if root_mode == "b" {
                "BEST_VERSION_BROOT"
            } else {
                "BEST_VERSION"
            };
            match IpcClient::query(PathBuf::from(sock).as_path(), &format!("{prefix} {atom}")) {
                Ok(resp) => {
                    if let Some(cpv) = resp.strip_prefix("OK ")
                        && !cpv.is_empty()
                    {
                        println!("{cpv}");
                        return ExitCode::SUCCESS;
                    }
                    ExitCode::FAILURE
                }
                Err(_) => ExitCode::FAILURE,
            }
        }
        HelperCmd::VerTest { v1, op, v2 } => {
            let (Ok(a), Ok(b)) = (v1.parse::<Version>(), v2.parse::<Version>()) else {
                return ExitCode::FAILURE;
            };
            let ok = match op.as_str() {
                "-eq" => a == b,
                "-ne" => a != b,
                "-lt" => a < b,
                "-le" => a <= b,
                "-gt" => a > b,
                "-ge" => a >= b,
                _ => false,
            };
            if ok {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
    }
}
