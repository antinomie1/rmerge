use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;

use compact_str::CompactString;
use rmerge_config::{PortageConfig, PortagePaths};
use rmerge_pms::{Cpv, Slot};
use tempfile::tempdir;

fn write(path: &Path, content: &str) {
    if let Some(p) = path.parent() {
        fs::create_dir_all(p).unwrap();
    }
    fs::write(path, content).unwrap();
}

#[test]
fn portage_use_stable_mask_use_expand_and_keywords_parity() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let profile = root.join("var/db/repos/gentoo/profiles/test");

    write(
        &profile.join("make.defaults"),
        "ARCH=\"amd64\"\nUSE=\"ssl\"\nUSE_EXPAND=\"L10N VIDEO_CARDS LUA_SINGLE_TARGET PYTHON_TARGETS\"\nLUA_SINGLE_TARGET=\"lua5-1\"\nPYTHON_TARGETS=\"python3_14\"\n",
    );
    write(
        &profile.join("use.stable.mask"),
        "python_targets_pypy3_12\n",
    );
    write(
        &profile.join("package.use.force"),
        "dev-lang/python-exec python_targets_pypy3_12 python_targets_python3_14\n",
    );

    fs::create_dir_all(root.join("etc/portage")).unwrap();
    symlink(&profile, root.join("etc/portage/make.profile")).unwrap();
    write(
        &root.join("etc/portage/make.conf"),
        "ACCEPT_KEYWORDS=\"amd64\"\nUSE=\"wayland\"\nL10N=\"en-US zh-CN\"\nEMERGE_DEFAULT_OPTS=\"--getbinpkg-exclude=dev-qt/*\"\n",
    );
    write(
        &root.join("etc/portage/package.use/00video"),
        "*/* VIDEO_CARDS: -* amdgpu radeonsi\n",
    );

    let cfg = PortageConfig::load(PortagePaths::new(root, root)).unwrap();

    // 1. Incremental make.conf preserves profile USE=ssl alongside user USE=wayland
    let curl_cpv: Cpv = "net-misc/curl-8.0".parse().unwrap();
    let curl_use = cfg.effective_use(
        &curl_cpv,
        &Slot::default(),
        Some("gentoo"),
        &["ssl".into(), "wayland".into()],
        &["amd64".into()],
    );
    assert!(curl_use.is_enabled("ssl"));
    assert!(curl_use.is_enabled("wayland"));

    // 2. User-configured L10N disables unlisted +l10n_* defaults on packages
    let vscode_cpv: Cpv = "app-editors/vscode-1.151.0".parse().unwrap();
    let vscode_use = cfg.effective_use(
        &vscode_cpv,
        &Slot::default(),
        Some("gentoo"),
        &["+l10n_af".into(), "+l10n_zh-CN".into()],
        &["-*".into(), "amd64".into()],
    );
    assert!(vscode_use.is_enabled("l10n_zh-CN"));
    assert!(!vscode_use.is_enabled("l10n_af"));
    assert!(cfg.is_keyword_accepted(
        &vscode_cpv,
        &Slot::default(),
        Some("gentoo"),
        &["-*".into(), "amd64".into()]
    ));

    // 3. Profile-only LUA_SINGLE_TARGET does NOT wipe ebuild `+lua_single_target_lua5-4`
    let libinput_cpv: Cpv = "dev-libs/libinput-1.31.3".parse().unwrap();
    let libinput_use = cfg.effective_use(
        &libinput_cpv,
        &Slot::default(),
        Some("gentoo"),
        &["+lua_single_target_lua5-4".into()],
        &["amd64".into()],
    );
    assert!(libinput_use.is_enabled("lua_single_target_lua5-4"));

    // 4. Scoped `VIDEO_CARDS: -*` does NOT wipe ordinary `+gawk` default
    let awk_cpv: Cpv = "app-alternatives/awk-4".parse().unwrap();
    let awk_use = cfg.effective_use(
        &awk_cpv,
        &Slot::default(),
        Some("gentoo"),
        &[
            "+gawk".into(),
            "video_cards_nvidia".into(),
            "video_cards_amdgpu".into(),
        ],
        &["amd64".into()],
    );
    assert!(awk_use.is_enabled("gawk"));
    assert!(awk_use.is_enabled("video_cards_amdgpu"));
    assert!(!awk_use.is_enabled("video_cards_nvidia"));

    // 5. use.stable.mask overrides package.use.force for stable packages, not ~amd64 packages
    let pyexec_cpv: Cpv = "dev-lang/python-exec-2.4.10".parse().unwrap();
    let stable_use = cfg.effective_use(
        &pyexec_cpv,
        &Slot::default(),
        Some("gentoo"),
        &[
            CompactString::new("python_targets_pypy3_12"),
            CompactString::new("python_targets_python3_14"),
        ],
        &["amd64".into()],
    );
    assert!(stable_use.is_enabled("python_targets_python3_14"));
    assert!(!stable_use.is_enabled("python_targets_pypy3_12"));
    assert!(stable_use.masked.contains("python_targets_pypy3_12"));

    // 6. EMERGE_DEFAULT_OPTS `--getbinpkg-exclude=dev-qt/*`
    let qt_cpv: Cpv = "dev-qt/qtbase-6.12.1".parse().unwrap();
    assert!(cfg.is_binpkg_excluded(&qt_cpv, &Slot::default(), Some("gentoo")));
    assert!(!cfg.is_binpkg_excluded(&curl_cpv, &Slot::default(), Some("gentoo")));
}
