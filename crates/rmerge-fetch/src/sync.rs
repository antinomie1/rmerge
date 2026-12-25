use std::fs;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use owo_colors::{OwoColorize, Stream, Style};
use rayon::prelude::*;
use rmerge_config::{PortageConfig, RepoConfig};

use crate::FetchError;

/// Options controlling parallel repository synchronization.
#[derive(Debug, Clone)]
pub struct SyncOptions {
    /// Maximum repositories synchronized concurrently.
    pub concurrency: usize,
    /// Hard wall-clock timeout per repository subprocess (prevents infinite hangs).
    pub timeout_secs: u64,
    /// Suppress per-repository live status lines.
    pub quiet: bool,
}

impl Default for SyncOptions {
    fn default() -> Self {
        Self {
            concurrency: 4,
            timeout_secs: 300,
            quiet: false,
        }
    }
}

/// Summary of a synchronized repository.
#[derive(Debug, Clone)]
pub struct SyncReport {
    pub repo: String,
    pub sync_type: String,
    pub uri: String,
    pub old_rev: Option<String>,
    pub new_rev: Option<String>,
    pub elapsed_ms: f64,
}

/// Synchronizes all `auto-sync = yes` repositories (or a single named repo) concurrently
/// with non-interactive subprocess isolation, disabled background `git gc`, and hard timeouts.
pub fn sync_repositories(
    config: &PortageConfig,
    only_repo: Option<&str>,
    opts: &SyncOptions,
) -> Result<Vec<SyncReport>, FetchError> {
    let targets: Vec<&RepoConfig> = config
        .repos
        .repos
        .values()
        .filter(|repo| match only_repo {
            Some(name) => repo.name == name,
            None => repo.auto_sync,
        })
        .collect();

    if targets.is_empty() {
        return Ok(Vec::new());
    }

    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(opts.concurrency.max(1).min(targets.len()))
        .build()
        .map_err(|e| FetchError::SyncFailed {
            repo: String::new(),
            reason: e.to_string(),
        })?;

    pool.install(|| {
        targets
            .par_iter()
            .map(|repo| {
                let sync_type = repo.sync_type.as_deref().unwrap_or("none").to_owned();
                let uri = repo.sync_uri.as_deref().unwrap_or("").to_owned();
                let old_rev = if sync_type == "git" {
                    git_head_short(&repo.location)
                } else {
                    None
                };
                if !opts.quiet && !uri.is_empty() {
                    eprintln!(
                        "  {} [{sync_type}] {} <- {uri}",
                        "->".if_supports_color(Stream::Stderr, |s| {
                            s.style(Style::new().cyan().bold())
                        }),
                        repo.name
                    );
                }
                let t0 = Instant::now();
                sync_one_repo(repo, opts.timeout_secs)?;
                let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
                let new_rev = if sync_type == "git" {
                    git_head_short(&repo.location)
                } else {
                    None
                };
                if !opts.quiet && !uri.is_empty() {
                    let rev_note = match (&old_rev, &new_rev) {
                        (Some(o), Some(n)) if o != n => format!("{o} -> {n}, "),
                        (Some(_), Some(n)) => format!("up to date @ {n}, "),
                        (None, Some(n)) => format!("cloned @ {n}, "),
                        _ => String::new(),
                    };
                    eprintln!(
                        "  {} {} ({rev_note}{:.1}s)",
                        "[ok]".if_supports_color(Stream::Stderr, |s| {
                            s.style(Style::new().green().bold())
                        }),
                        repo.name,
                        elapsed_ms / 1000.0
                    );
                }
                Ok(SyncReport {
                    repo: repo.name.to_string(),
                    sync_type,
                    uri,
                    old_rev,
                    new_rev,
                    elapsed_ms,
                })
            })
            .collect()
    })
}

fn git_head_short(location: &std::path::Path) -> Option<String> {
    if !location.join(".git").exists() {
        return None;
    }
    Command::new("git")
        .args([
            "-C",
            &location.to_string_lossy(),
            "rev-parse",
            "--short",
            "HEAD",
        ])
        .stdin(Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .filter(|s| !s.is_empty())
}

fn sync_one_repo(repo: &RepoConfig, timeout_secs: u64) -> Result<(), FetchError> {
    let Some(sync_type) = repo.sync_type.as_deref() else {
        return Ok(());
    };
    let Some(uri) = repo.sync_uri.as_deref() else {
        return Ok(());
    };

    match sync_type {
        "git" => sync_git_repo(repo, uri, timeout_secs),
        "rsync" => {
            fs::create_dir_all(&repo.location).map_err(|source| FetchError::Io {
                path: repo.location.clone(),
                source,
            })?;
            let src = if uri.ends_with('/') {
                uri.to_owned()
            } else {
                format!("{uri}/")
            };
            let mut cmd = Command::new("rsync");
            cmd.stdin(Stdio::null()).args([
                "-rlptDz",
                "--delete",
                "--timeout=60",
                "--contimeout=20",
                "--exclude=/distfiles",
                "--exclude=/local",
                "--exclude=/packages",
                &src,
                &repo.location.to_string_lossy(),
            ]);
            run_with_timeout(cmd, repo.name.as_str(), timeout_secs)
        }
        other => Err(FetchError::SyncFailed {
            repo: repo.name.to_string(),
            reason: format!("unsupported sync-type: {other}"),
        }),
    }
}

/// Builds a non-interactive `git` command with disabled background `gc`/`maintenance`
/// and server-packing-friendly HTTP settings (avoids premature `curl 28` aborts on large
/// repos like `gentoo.git`).
fn git_base_cmd(force_http11: bool) -> Command {
    let mut cmd = Command::new("git");
    cmd.env("GIT_TERMINAL_PROMPT", "0")
        .env("GCM_INTERACTIVE", "never")
        .env(
            "GIT_SSH_COMMAND",
            "ssh -o BatchMode=yes -o ConnectTimeout=15",
        )
        .stdin(Stdio::null())
        .args([
            "-c",
            "gc.auto=0",
            "-c",
            "maintenance.auto=false",
            "-c",
            "http.lowSpeedLimit=1",
            "-c",
            "http.lowSpeedTime=120",
            "-c",
            "http.postBuffer=524288000",
        ]);
    if force_http11 {
        cmd.args(["-c", "http.version=HTTP/1.1"]);
    }
    cmd
}

fn sync_git_repo(repo: &RepoConfig, uri: &str, timeout_secs: u64) -> Result<(), FetchError> {
    let loc_str = repo.location.to_string_lossy().into_owned();
    let is_existing = repo.location.join(".git").exists();
    let is_shallow = repo.location.join(".git/shallow").is_file();
    let depth = repo.sync_depth.or_else(|| is_shallow.then_some(1));

    if !is_existing {
        if let Some(parent) = repo.location.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let clone_depth = repo.sync_depth.unwrap_or(1);
        let run_clone = |http11: bool| {
            let mut cmd = git_base_cmd(http11);
            cmd.arg("clone");
            if clone_depth > 0 {
                cmd.args(["--depth", &clone_depth.to_string()]);
            }
            cmd.args([uri, &loc_str]);
            run_with_timeout(cmd, repo.name.as_str(), timeout_secs)
        };
        return match run_clone(false) {
            Ok(()) => Ok(()),
            Err(e) if is_transient_git_http_err(&e) => run_clone(true),
            Err(e) => Err(e),
        };
    }

    // Keep `remote.origin.url` aligned with `/etc/portage/repos.conf` if user switched mirrors.
    let mut set_url = git_base_cmd(false);
    set_url.args(["-C", &loc_str, "remote", "set-url", "origin", uri]);
    let _ = run_with_timeout(set_url, repo.name.as_str(), 15);

    // Determine upstream branch (if tracking a specific branch like `stable`, fetch that ref).
    let upstream_branch = Command::new("git")
        .args(["-C", &loc_str, "symbolic-ref", "--short", "HEAD"])
        .stdin(Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .filter(|b| !b.is_empty());

    let run_fetch = |http11: bool| {
        let mut cmd = git_base_cmd(http11);
        cmd.args(["-C", &loc_str, "fetch", "--no-tags", "origin"]);
        if let Some(d) = depth
            && d > 0
        {
            cmd.args(["--depth", &d.to_string()]);
        }
        if let Some(ref br) = upstream_branch {
            cmd.arg(br);
        }
        run_with_timeout(cmd, repo.name.as_str(), timeout_secs)
    };

    match run_fetch(false) {
        Ok(()) => {}
        Err(e) if is_transient_git_http_err(&e) => run_fetch(true)?,
        Err(e) => return Err(e),
    }

    // Fast-forward merge `FETCH_HEAD`; on shallow repos where upstream squashed/rebased history
    // (common on Gentoo git mirrors), fall back cleanly to `git reset --hard FETCH_HEAD`.
    let mut merge = git_base_cmd(false);
    merge.args([
        "-C",
        &loc_str,
        "merge",
        "--ff-only",
        "--no-stat",
        "FETCH_HEAD",
    ]);
    if let Err(merge_err) = run_with_timeout(merge, repo.name.as_str(), 60) {
        if is_shallow || depth.is_some() {
            let mut reset = git_base_cmd(false);
            reset.args(["-C", &loc_str, "reset", "--hard", "FETCH_HEAD"]);
            run_with_timeout(reset, repo.name.as_str(), 60)?;
        } else {
            return Err(merge_err);
        }
    }

    Ok(())
}

fn is_transient_git_http_err(err: &FetchError) -> bool {
    let msg = err.to_string();
    msg.contains("RPC")
        || msg.contains("curl 28")
        || msg.contains("curl 18")
        || msg.contains("curl 56")
        || msg.contains("HTTP/2")
        || msg.contains("HTTP2")
        || msg.contains("early EOF")
        || msg.contains("包头")
}

/// Spawns a subprocess with anonymous temporary files for stdout/stderr (completely immune
/// to pipe deadlocks or detached grandchildren keeping FDs open after exit) and enforces a strict
/// wall-clock timeout.
fn run_with_timeout(
    mut cmd: Command,
    repo_name: &str,
    timeout_secs: u64,
) -> Result<(), FetchError> {
    use std::io::{Read, Seek, SeekFrom};

    let mut err_file = tempfile::tempfile().map_err(|e| FetchError::SyncFailed {
        repo: repo_name.to_owned(),
        reason: e.to_string(),
    })?;
    let err_fd = err_file.try_clone().map_err(|e| FetchError::SyncFailed {
        repo: repo_name.to_owned(),
        reason: e.to_string(),
    })?;

    cmd.stdout(Stdio::null()).stderr(Stdio::from(err_fd));

    let mut child = cmd.spawn().map_err(|e| FetchError::SyncFailed {
        repo: repo_name.to_owned(),
        reason: e.to_string(),
    })?;

    let deadline = Instant::now() + Duration::from_secs(timeout_secs.max(1));
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Ok(st),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break Err(format!("timed out after {timeout_secs}s"));
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                break Err(e.to_string());
            }
        }
    };

    let mut err_msg = String::new();
    if err_file.seek(SeekFrom::Start(0)).is_ok() {
        let _ = err_file.read_to_string(&mut err_msg);
    }

    match status {
        Ok(st) if st.success() => Ok(()),
        Ok(st) => Err(FetchError::SyncFailed {
            repo: repo_name.to_owned(),
            reason: format!(
                "exited with {:?}{}",
                st.code(),
                if err_msg.trim().is_empty() {
                    String::new()
                } else {
                    format!(": {}", err_msg.trim())
                }
            ),
        }),
        Err(msg) => Err(FetchError::SyncFailed {
            repo: repo_name.to_owned(),
            reason: msg,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rmerge_config::PortagePaths;
    use tempfile::tempdir;

    #[test]
    fn parallel_git_sync_completes_and_exits_cleanly() {
        let dir = tempdir().unwrap();
        let root = dir.path();

        // Create two local bare origin git repos and clone them as configured overlays
        for name in ["repo-a", "repo-b"] {
            let origin = root.join(format!("origins/{name}.git"));
            let work = root.join(format!("work/{name}"));
            let local_repo = root.join(format!("var/db/repos/{name}"));
            fs::create_dir_all(&origin).unwrap();
            fs::create_dir_all(&work).unwrap();

            assert!(
                Command::new("git")
                    .args(["init", "--bare", &origin.to_string_lossy()])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .unwrap()
                    .success()
            );
            assert!(
                Command::new("git")
                    .args(["clone", &origin.to_string_lossy(), &work.to_string_lossy()])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .unwrap()
                    .success()
            );
            fs::write(work.join("README"), format!("init {name}\n")).unwrap();
            assert!(
                Command::new("git")
                    .args(["-C", &work.to_string_lossy(), "add", "."])
                    .status()
                    .unwrap()
                    .success()
            );
            assert!(
                Command::new("git")
                    .args([
                        "-C",
                        &work.to_string_lossy(),
                        "-c",
                        "user.name=test",
                        "-c",
                        "user.email=test@localhost",
                        "-c",
                        "commit.gpgsign=false",
                        "commit",
                        "-m",
                        "init",
                    ])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .unwrap()
                    .success()
            );
            assert!(
                Command::new("git")
                    .args(["-C", &work.to_string_lossy(), "push", "origin", "HEAD"])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .unwrap()
                    .success()
            );
            // Initial clone into var/db/repos/<name>
            assert!(
                Command::new("git")
                    .args([
                        "clone",
                        &origin.to_string_lossy(),
                        &local_repo.to_string_lossy(),
                    ])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .unwrap()
                    .success()
            );
            // Push a new commit to origin so sync actually pulls updates
            fs::write(work.join("UPDATED"), "v2\n").unwrap();
            assert!(
                Command::new("git")
                    .args(["-C", &work.to_string_lossy(), "add", "."])
                    .status()
                    .unwrap()
                    .success()
            );
            assert!(
                Command::new("git")
                    .args([
                        "-C",
                        &work.to_string_lossy(),
                        "-c",
                        "user.name=test",
                        "-c",
                        "user.email=test@localhost",
                        "-c",
                        "commit.gpgsign=false",
                        "commit",
                        "-m",
                        "update",
                    ])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .unwrap()
                    .success()
            );
            assert!(
                Command::new("git")
                    .args(["-C", &work.to_string_lossy(), "push", "origin", "HEAD"])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .unwrap()
                    .success()
            );
        }

        fs::create_dir_all(root.join("etc/portage/repos.conf")).unwrap();
        fs::write(
            root.join("etc/portage/repos.conf/test.conf"),
            format!(
                "[DEFAULT]\nmain-repo = repo-a\n\n[repo-a]\nlocation = {}\nsync-type = git\nsync-uri = {}\nauto-sync = yes\n\n[repo-b]\nlocation = {}\nsync-type = git\nsync-uri = {}\nauto-sync = yes\n",
                root.join("var/db/repos/repo-a").display(),
                root.join("origins/repo-a.git").display(),
                root.join("var/db/repos/repo-b").display(),
                root.join("origins/repo-b.git").display(),
            ),
        )
        .unwrap();

        let cfg = PortageConfig::load(PortagePaths::new(root, root)).unwrap();
        let reports = sync_repositories(&cfg, None, &SyncOptions::default()).unwrap();
        assert_eq!(reports.len(), 2);
        assert!(root.join("var/db/repos/repo-a/UPDATED").is_file());
        assert!(root.join("var/db/repos/repo-b/UPDATED").is_file());
    }

    #[test]
    fn subprocess_returns_immediately_even_if_grandchild_inherits_fds() {
        let t0 = Instant::now();
        let mut cmd = Command::new("/bin/bash");
        cmd.args(["-c", "(sleep 5 >/dev/null 2>&1 &) ; echo done"]);
        run_with_timeout(cmd, "grandchild-test", 10).unwrap();
        assert!(
            t0.elapsed() < Duration::from_secs(2),
            "run_with_timeout blocked on detached grandchild: {:?}",
            t0.elapsed()
        );
    }

    #[test]
    fn subprocess_enforces_hard_timeout() {
        let t0 = Instant::now();
        let mut cmd = Command::new("/bin/bash");
        cmd.args(["-c", "sleep 10"]);
        let err = run_with_timeout(cmd, "timeout-test", 1).unwrap_err();
        assert!(err.to_string().contains("timed out"));
        assert!(t0.elapsed() < Duration::from_secs(4));
    }
}
