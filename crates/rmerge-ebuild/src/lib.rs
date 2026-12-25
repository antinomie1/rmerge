#![doc = "Clean-room ebuild execution engine, persistent IPC server, and Linux kernel sandbox."]

pub mod ipc;
pub mod sandbox;

use std::fs::{self, File};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use bzip2::Compression;
use bzip2::write::BzEncoder;
use rmerge_config::{EffectiveUse, PortageConfig};
use rmerge_pms::Cpv;
use rmerge_repo::{EbuildRecord, Vdb};
use thiserror::Error;

pub use ipc::{IpcClient, IpcServer};
pub use sandbox::{SandboxPolicy, apply_sandbox_and_exec};

/// Embedded clean-room BSD-2-Clause PMS EAPI 0-9 shell helper library.
pub const PMS_SHIM_SCRIPT: &str = include_str!("pms_shim.sh");

#[derive(Debug, Error)]
pub enum EbuildError {
    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error(
        "ebuild phase '{phase}' failed for {cpv} with exit code {code}\n  log: {log_path}{log_tail}"
    )]
    PhaseFailed {
        cpv: String,
        phase: String,
        code: i32,
        log_path: PathBuf,
        log_tail: String,
    },
    #[error("sandbox error: {0}")]
    Sandbox(String),
    #[error("IPC error: {0}")]
    Ipc(String),
    #[error("missing ebuild file: {0}")]
    MissingEbuild(PathBuf),
}

/// PMS ebuild execution phases in lifecycle order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EbuildPhase {
    Pretend,
    Setup,
    Unpack,
    Prepare,
    Configure,
    Compile,
    Test,
    Install,
    Preinst,
    Postinst,
    Prerm,
    Postrm,
}

impl EbuildPhase {
    pub const fn func_name(self) -> &'static str {
        match self {
            Self::Pretend => "pkg_pretend",
            Self::Setup => "pkg_setup",
            Self::Unpack => "src_unpack",
            Self::Prepare => "src_prepare",
            Self::Configure => "src_configure",
            Self::Compile => "src_compile",
            Self::Test => "src_test",
            Self::Install => "src_install",
            Self::Preinst => "pkg_preinst",
            Self::Postinst => "pkg_postinst",
            Self::Prerm => "pkg_prerm",
            Self::Postrm => "pkg_postrm",
        }
    }

    pub const fn is_network_isolated(self) -> bool {
        matches!(
            self,
            Self::Unpack
                | Self::Prepare
                | Self::Configure
                | Self::Compile
                | Self::Test
                | Self::Install
        )
    }

    pub const fn is_sandboxed(self) -> bool {
        matches!(
            self,
            Self::Unpack
                | Self::Prepare
                | Self::Configure
                | Self::Compile
                | Self::Test
                | Self::Install
        )
    }
}

/// Directory layout for a single package build under `${PORTAGE_TMPDIR}/portage/<cat>/<pf>`.
#[derive(Debug, Clone)]
pub struct BuildDirs {
    pub base: PathBuf,
    pub work: PathBuf,
    pub image: PathBuf,
    pub temp: PathBuf,
    pub home: PathBuf,
}

impl BuildDirs {
    pub fn prepare(tmpdir: &Path, cpv: &Cpv) -> Result<Self, EbuildError> {
        let base = tmpdir
            .join("portage")
            .join(cpv.category.as_str())
            .join(cpv.pf());
        let work = base.join("work");
        let image = base.join("image");
        let temp = base.join("temp");
        let home = base.join("homedir");

        for dir in [&base, &work, &image, &temp, &home] {
            fs::create_dir_all(dir).map_err(|source| EbuildError::Io {
                path: dir.clone(),
                source,
            })?;
        }
        Ok(Self {
            base,
            work,
            image,
            temp,
            home,
        })
    }

    pub fn env_snapshot_path(&self) -> PathBuf {
        self.temp.join("environment")
    }

    pub fn ipc_socket_path(&self) -> PathBuf {
        self.temp.join("rmerge.ipc")
    }

    pub fn build_log_path(&self) -> PathBuf {
        self.temp.join("build.log")
    }

    pub fn cleanup(&self) -> Result<(), EbuildError> {
        if self.base.exists() {
            fs::remove_dir_all(&self.base).map_err(|source| EbuildError::Io {
                path: self.base.clone(),
                source,
            })?;
        }
        Ok(())
    }
}

/// Optional callbacks for live build phase transitions and stdout/stderr streaming.
#[derive(Default)]
pub struct BuildHooks<'h> {
    /// Invoked immediately before each PMS phase starts (e.g. `src_unpack`, `src_compile`).
    pub on_phase: Option<&'h (dyn Fn(EbuildPhase) + Sync)>,
    /// Invoked for each line written to stdout/stderr during a phase when live streaming is enabled.
    /// When `None`, child stdout/stderr redirect directly to `build.log` with zero pipe overhead.
    pub on_output_line: Option<&'h (dyn Fn(&str) + Sync)>,
}

impl std::fmt::Debug for BuildHooks<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BuildHooks")
            .field("on_phase", &self.on_phase.is_some())
            .field("on_output_line", &self.on_output_line.is_some())
            .finish()
    }
}

/// Executes ebuild phases cleanly via `/bin/bash` with Unix socket IPC and optional Linux sandbox.
#[derive(Debug)]
pub struct EbuildRunner<'a> {
    pub config: &'a PortageConfig,
    pub vdb: &'a Vdb,
    pub rmerge_bin: PathBuf,
    pub enable_sandbox: bool,
    pub enable_network_sandbox: bool,
}

impl<'a> EbuildRunner<'a> {
    pub fn new(config: &'a PortageConfig, vdb: &'a Vdb) -> Self {
        let rmerge_bin = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("rmerge"));
        Self {
            config,
            vdb,
            rmerge_bin,
            enable_sandbox: config.has_feature("sandbox"),
            enable_network_sandbox: config.has_feature("network-sandbox"),
        }
    }

    /// Runs a sequence of build phases (`src_unpack` .. `src_install`) for `record`, returning
    /// the populated `BuildDirs` (with `${D}` ready for `rmerge-merge`) and compressed `environment.bz2`.
    pub fn build_package(
        &self,
        record: &EbuildRecord,
        repo_root: &Path,
        eff_use: &EffectiveUse,
        distfiles: &[String],
        run_tests: bool,
    ) -> Result<(BuildDirs, Vec<u8>), EbuildError> {
        self.build_package_with_hooks(
            record,
            repo_root,
            eff_use,
            distfiles,
            run_tests,
            &BuildHooks::default(),
        )
    }

    /// Runs a sequence of build phases (`src_unpack` .. `src_install`) with optional live phase
    /// and stdout/stderr streaming hooks.
    pub fn build_package_with_hooks(
        &self,
        record: &EbuildRecord,
        repo_root: &Path,
        eff_use: &EffectiveUse,
        distfiles: &[String],
        run_tests: bool,
        hooks: &BuildHooks<'_>,
    ) -> Result<(BuildDirs, Vec<u8>), EbuildError> {
        let ebuild_path = record.ebuild_path(repo_root);
        if !ebuild_path.is_file() {
            return Err(EbuildError::MissingEbuild(ebuild_path));
        }

        let dirs = BuildDirs::prepare(&self.config.tmpdir, &record.cpv)?;
        let shim_path = dirs.temp.join("rmerge-pms.sh");
        fs::write(&shim_path, PMS_SHIM_SCRIPT).map_err(|source| EbuildError::Io {
            path: shim_path.clone(),
            source,
        })?;

        // Collect all repo eclass search paths (own repo + masters + main repo).
        let mut eclass_dirs = Vec::new();
        let own_eclass = repo_root.join("eclass");
        if own_eclass.is_dir() {
            eclass_dirs.push(own_eclass);
        }
        for r in self.config.repos.repos.values() {
            let ec = r.location.join("eclass");
            if ec.is_dir() && !eclass_dirs.contains(&ec) {
                eclass_dirs.push(ec);
            }
        }

        // Start lightweight IPC server for `has_version` / `best_version`.
        let ipc_server = IpcServer::start(&dirs.ipc_socket_path(), self.vdb)?;

        let mut phases = vec![
            EbuildPhase::Setup,
            EbuildPhase::Unpack,
            EbuildPhase::Prepare,
            EbuildPhase::Configure,
            EbuildPhase::Compile,
        ];
        if run_tests {
            phases.push(EbuildPhase::Test);
        }
        phases.push(EbuildPhase::Install);

        for phase in phases {
            self.run_single_phase_with_hooks(
                record,
                &ebuild_path,
                &shim_path,
                &dirs,
                &eclass_dirs,
                eff_use,
                distfiles,
                phase,
                hooks,
            )?;
        }

        drop(ipc_server);

        // Compress captured environment into Portage-compatible `environment.bz2`.
        let raw_env = fs::read(dirs.env_snapshot_path()).unwrap_or_default();
        let mut encoder = BzEncoder::new(Vec::new(), Compression::default());
        let _ = encoder.write_all(&raw_env);
        let env_bz2 = encoder.finish().unwrap_or_default();

        Ok((dirs, env_bz2))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn run_single_phase(
        &self,
        record: &EbuildRecord,
        ebuild_path: &Path,
        shim_path: &Path,
        dirs: &BuildDirs,
        eclass_dirs: &[PathBuf],
        eff_use: &EffectiveUse,
        distfiles: &[String],
        phase: EbuildPhase,
    ) -> Result<(), EbuildError> {
        self.run_single_phase_with_hooks(
            record,
            ebuild_path,
            shim_path,
            dirs,
            eclass_dirs,
            eff_use,
            distfiles,
            phase,
            &BuildHooks::default(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn run_single_phase_with_hooks(
        &self,
        record: &EbuildRecord,
        ebuild_path: &Path,
        shim_path: &Path,
        dirs: &BuildDirs,
        eclass_dirs: &[PathBuf],
        eff_use: &EffectiveUse,
        distfiles: &[String],
        phase: EbuildPhase,
        hooks: &BuildHooks<'_>,
    ) -> Result<(), EbuildError> {
        if let Some(on_phase) = hooks.on_phase {
            on_phase(phase);
        }

        let mut log_file = File::options()
            .create(true)
            .append(true)
            .open(dirs.build_log_path())
            .map_err(|source| EbuildError::Io {
                path: dirs.build_log_path(),
                source,
            })?;

        let bash_cmd = format!(
            "source '{}' && rmerge_run_phase '{}' '{}'",
            shim_path.display(),
            ebuild_path.display(),
            phase.func_name()
        );

        let use_list: Vec<&str> = eff_use
            .enabled
            .iter()
            .map(compact_str::CompactString::as_str)
            .collect();
        let eclass_path_joined = eclass_dirs
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(":");

        let filesdir = ebuild_path
            .parent()
            .map(|p| p.join("files"))
            .unwrap_or_default();

        let mut cmd = if self.enable_sandbox && phase.is_sandboxed() {
            let mut c = Command::new(&self.rmerge_bin);
            c.arg("__sandbox-exec");
            if self.enable_network_sandbox && phase.is_network_isolated() {
                c.arg("--net-isolate");
            }
            c.arg("--rw").arg(&dirs.base);
            c.arg("--rw").arg("/tmp");
            c.arg("--");
            c.arg("/bin/bash").arg("-c").arg(&bash_cmd);
            c
        } else {
            let mut c = Command::new("/bin/bash");
            c.arg("-c").arg(&bash_cmd);
            c
        };

        // Export all configured `make.conf` / profile variables first (including `LC_MESSAGES`,
        // `COMMON_FLAGS`, `CFLAGS`, `CXXFLAGS`, `FCFLAGS`, `FFLAGS`, `LDFLAGS`, `MAKEOPTS`,
        // `VIDEO_CARDS`, `L10N`, `LIBDIR_*`, `CHOST_*`, `MULTILIB_ABIS`, etc.), then apply
        // authoritative PMS Section 11.1 phase variables on top.
        for (k, v) in &self.config.vars {
            if !k.is_empty() && k != "PATH" {
                cmd.env(k, v);
            }
        }

        // Populate standard PMS Section 11.1 environment variables.
        let p = record.cpv.p();
        let pf = record.cpv.pf();
        let pv = record.cpv.version.without_revision().to_string();
        let pr = format!("r{}", record.cpv.version.revision_digits());
        let pvr = record.cpv.version.to_string();
        let s_dir = dirs.work.join(&p);
        let arch = self.config.var("ARCH").unwrap_or("amd64").trim();
        let default_abi = self.config.var("DEFAULT_ABI").unwrap_or(arch).trim();

        cmd.env("EAPI", record.meta.eapi.to_string())
            .env("ARCH", arch)
            .env("ABI", self.config.var("ABI").unwrap_or(default_abi).trim())
            .env("DEFAULT_ABI", default_abi)
            .env(
                "LIBDIR_amd64",
                self.config.var("LIBDIR_amd64").unwrap_or("lib64"),
            )
            .env("CATEGORY", record.cpv.category.as_str())
            .env("PN", record.cpv.package.as_str())
            .env("PV", &pv)
            .env("PR", &pr)
            .env("PVR", &pvr)
            .env("P", &p)
            .env("PF", &pf)
            .env("SLOT", record.meta.slot.to_string())
            .env("USE", use_list.join(" "))
            .env("A", distfiles.join(" "))
            .env("MERGE_TYPE", "source")
            .env("PORTAGE_TMPDIR", &self.config.tmpdir)
            .env("WORKDIR", &dirs.work)
            .env("S", &s_dir)
            .env("D", format!("{}/", dirs.image.display()))
            .env("ED", format!("{}/", dirs.image.display()))
            .env("T", &dirs.temp)
            .env("HOME", &dirs.home)
            .env("FILESDIR", &filesdir)
            .env("DISTDIR", &self.config.distdir)
            .env("ROOT", format!("{}/", self.config.paths.root.display()))
            .env("EROOT", format!("{}/", self.config.paths.root.display()))
            .env("EPREFIX", "")
            .env("BROOT", "")
            .env("SYSROOT", format!("{}/", self.config.paths.root.display()))
            .env("ESYSROOT", format!("{}/", self.config.paths.root.display()))
            .env(
                "EBUILD_PHASE",
                phase.func_name().split('_').nth(1).unwrap_or(""),
            )
            .env("EBUILD_PHASE_FUNC", phase.func_name())
            .env("RMERGE_BIN", &self.rmerge_bin)
            .env("RMERGE_IPC_SOCK", dirs.ipc_socket_path())
            .env("RMERGE_ECLASS_DIRS", eclass_path_joined)
            .env("RMERGE_ENV_FILE", dirs.env_snapshot_path())
            .env(
                "RMERGE_USER_PATCHES_DIR",
                self.config
                    .paths
                    .etc_portage()
                    .join("patches")
                    .join(record.cpv.category.as_str()),
            );

        cmd.current_dir(&dirs.work).stdin(Stdio::null());

        let status = if let Some(on_line) = hooks.on_output_line {
            let (reader, writer) = std::io::pipe().map_err(|source| EbuildError::Io {
                path: dirs.build_log_path(),
                source,
            })?;
            let writer_err = writer.try_clone().map_err(|source| EbuildError::Io {
                path: dirs.build_log_path(),
                source,
            })?;
            cmd.stdout(Stdio::from(writer))
                .stderr(Stdio::from(writer_err));

            let mut child = cmd.spawn().map_err(|source| EbuildError::Io {
                path: PathBuf::from("/bin/bash"),
                source,
            })?;
            // Drop parent copies of the pipe write ends immediately so EOF triggers cleanly on exit.
            drop(cmd);

            let wait_res = std::thread::scope(|scope| {
                let tee_handle = scope.spawn(move || {
                    let mut buf_reader = BufReader::new(reader);
                    let mut raw_line = Vec::with_capacity(256);
                    while let Ok(n) = buf_reader.read_until(b'\n', &mut raw_line) {
                        if n == 0 {
                            break;
                        }
                        let _ = log_file.write_all(&raw_line);
                        let text = String::from_utf8_lossy(&raw_line);
                        let trimmed = text.trim_end_matches(['\r', '\n']);
                        // Collapse carriage-return progress overwrites cleanly so terminal bars stay intact.
                        let display = trimmed
                            .rsplit('\r')
                            .find(|seg| !seg.is_empty())
                            .unwrap_or(trimmed);
                        on_line(display);
                        raw_line.clear();
                    }
                    let _ = log_file.flush();
                });

                let st = child.wait().map_err(|source| EbuildError::Io {
                    path: PathBuf::from("/bin/bash"),
                    source,
                });
                let _ = tee_handle.join();
                st
            });
            wait_res?
        } else {
            let log_err = log_file.try_clone().map_err(|source| EbuildError::Io {
                path: dirs.build_log_path(),
                source,
            })?;
            cmd.stdout(Stdio::from(log_file))
                .stderr(Stdio::from(log_err));

            cmd.status().map_err(|source| EbuildError::Io {
                path: PathBuf::from("/bin/bash"),
                source,
            })?
        };

        if !status.success() {
            let log_path = dirs.build_log_path();
            let log_tail = fs::read_to_string(&log_path)
                .ok()
                .map(|raw| {
                    let lines: Vec<&str> = raw.lines().filter(|l| !l.trim().is_empty()).collect();
                    let start = lines.len().saturating_sub(20);
                    if start < lines.len() {
                        format!("\n{}", lines[start..].join("\n"))
                    } else {
                        String::new()
                    }
                })
                .unwrap_or_default();
            return Err(EbuildError::PhaseFailed {
                cpv: record.cpv.to_string(),
                phase: phase.func_name().to_owned(),
                code: status.code().unwrap_or(-1),
                log_path,
                log_tail,
            });
        }

        Ok(())
    }
}
