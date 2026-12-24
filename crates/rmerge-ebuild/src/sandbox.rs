use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;

use landlock::{
    ABI, Access, AccessFs, PathBeneath, PathFd, Ruleset, RulesetAttr, RulesetCreatedAttr,
};

use crate::EbuildError;

/// Linux kernel sandbox policy applied inside `rmerge __sandbox-exec` (100% safe Rust).
#[derive(Debug, Clone)]
pub struct SandboxPolicy {
    pub rw_paths: Vec<PathBuf>,
    pub isolate_network: bool,
}

/// Applies Landlock filesystem restrictions to the current process, then replaces the
/// process image with `program` via safe `CommandExt::exec` (optionally wrapped with
/// `unshare -r -n` when network isolation is requested and available).
pub fn apply_sandbox_and_exec(
    policy: &SandboxPolicy,
    program: &str,
    args: &[String],
) -> Result<(), EbuildError> {
    // 1. Landlock LSM filesystem confinement: read-only root + explicit writable directories.
    let _ = apply_landlock(&policy.rw_paths);

    // 2. Optional network namespace isolation via util-linux `unshare` (keeps crate 100% safe).
    if policy.isolate_network && PathBuf::from("/usr/bin/unshare").is_file() {
        let probe = Command::new("/usr/bin/unshare")
            .args(["-r", "-n", "--", "/bin/true"])
            .output();
        if probe.is_ok_and(|o| o.status.success()) {
            let err = Command::new("/usr/bin/unshare")
                .args(["-r", "-n", "--", program])
                .args(args)
                .exec();
            return Err(EbuildError::Sandbox(format!("exec unshare failed: {err}")));
        }
    }

    // 3. Replace current process with target command (safe std wrapper over execvp).
    let err = Command::new(program).args(args).exec();
    Err(EbuildError::Sandbox(format!(
        "exec {program} failed: {err}"
    )))
}

fn apply_landlock(rw_paths: &[PathBuf]) -> Result<(), EbuildError> {
    let abi = ABI::V3;
    let read_access = AccessFs::from_read(abi);
    let full_access = AccessFs::from_all(abi);

    let mut ruleset = Ruleset::default()
        .handle_access(full_access)
        .map_err(|e| EbuildError::Sandbox(e.to_string()))?
        .create()
        .map_err(|e| EbuildError::Sandbox(e.to_string()))?;

    // Allow read/execute everywhere under `/`.
    if let Ok(root_fd) = PathFd::new("/") {
        ruleset = ruleset
            .add_rule(PathBeneath::new(root_fd, read_access))
            .map_err(|e| EbuildError::Sandbox(e.to_string()))?;
    }

    // Allow full read/write on build directories and standard device nodes.
    let mut allowed = rw_paths.to_vec();
    for std_rw in ["/dev/null", "/dev/zero", "/dev/tty", "/dev/pts", "/dev/shm"] {
        allowed.push(PathBuf::from(std_rw));
    }

    for path in allowed {
        if path.exists()
            && let Ok(fd) = PathFd::new(&path)
        {
            ruleset = ruleset
                .add_rule(PathBeneath::new(fd, full_access))
                .map_err(|e| EbuildError::Sandbox(e.to_string()))?;
        }
    }

    ruleset
        .restrict_self()
        .map_err(|e| EbuildError::Sandbox(e.to_string()))?;
    Ok(())
}
