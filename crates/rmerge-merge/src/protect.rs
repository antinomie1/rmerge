use std::path::{Path, PathBuf};

use rmerge_repo::crypto::compute_file_md5;

/// Resolves target write path under Gentoo `CONFIG_PROTECT` rules:
/// - If `live_dst` does not exist or has identical MD5 to the new file, writes directly to `live_dst`.
/// - Otherwise returns the first unused `._cfgNNNN_<name>` sibling path compatible with
///   `dispatch-conf` and `etc-update`.
pub fn resolve_protected_path(live_dst: &Path, new_md5: &str) -> (PathBuf, bool) {
    if !live_dst.exists() {
        return (live_dst.to_path_buf(), false);
    }
    if let Ok(live_md5) = compute_file_md5(live_dst)
        && live_md5.eq_ignore_ascii_case(new_md5)
    {
        return (live_dst.to_path_buf(), false);
    }

    let fname = live_dst
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("config");
    let parent = live_dst.parent().unwrap_or_else(|| Path::new("/"));

    for idx in 0..10_000u32 {
        let candidate = parent.join(format!("._cfg{idx:04}_{fname}"));
        if !candidate.exists() {
            return (candidate, true);
        }
        if let Ok(existing_md5) = compute_file_md5(&candidate)
            && existing_md5.eq_ignore_ascii_case(new_md5)
        {
            return (candidate, true);
        }
    }

    (live_dst.to_path_buf(), false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn generates_portage_cfg_protection_names() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("hosts");
        fs::write(&target, b"127.0.0.1 localhost\n").unwrap();
        let live_md5 = compute_file_md5(&target).unwrap();

        // Identical content -> no ._cfg file created
        let (p1, prot1) = resolve_protected_path(&target, &live_md5);
        assert!(!prot1);
        assert_eq!(p1, target);

        // Modified content -> ._cfg0000_hosts
        let (p2, prot2) = resolve_protected_path(&target, "00000000000000000000000000000000");
        assert!(prot2);
        assert_eq!(p2, dir.path().join("._cfg0000_hosts"));
    }
}
