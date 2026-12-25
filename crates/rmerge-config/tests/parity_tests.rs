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

#[test]
fn make_conf_emerge_defaults_install_mask_license_and_thirdpartymirrors() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let repo = root.join("var/db/repos/gentoo");
    let profile = repo.join("profiles/test");

    write(&profile.join("make.defaults"), "ARCH=\"amd64\"\n");
    write(
        &repo.join("profiles/license_groups"),
        "FREE @FREE-SOFTWARE\nFREE-SOFTWARE MIT Apache-2.0 GPL-2\nNONFREE Proprietary\n",
    );
    write(
        &repo.join("profiles/thirdpartymirrors"),
        "gnu https://ftpmirror.gnu.org/gnu https://ftp.gnu.org/gnu\n",
    );
    write(
        &root.join("etc/portage/repos.conf/gentoo.conf"),
        &format!(
            "[DEFAULT]\nmain-repo = gentoo\n\n[gentoo]\nlocation = {}\n",
            repo.display()
        ),
    );
    fs::create_dir_all(root.join("etc/portage")).unwrap();
    symlink(&profile, root.join("etc/portage/make.profile")).unwrap();
    write(
        &root.join("etc/portage/make.conf"),
        r#"ACCEPT_KEYWORDS="amd64"
ACCEPT_LICENSE="-* @FREE"
FEATURES="noman nodoc"
INSTALL_MASK="/usr/share/gtk-doc *.la"
EMERGE_DEFAULT_OPTS="--jobs=4 --load-average=6.5 --ask --verbose --with-bdeps=y --getbinpkg --buildpkg --quiet-build --usepkg-exclude=dev-qt/*"
"#,
    );
    write(
        &root.join("etc/portage/package.license"),
        "app-misc/prop Proprietary\n",
    );

    let cfg = PortageConfig::load(PortagePaths::new(root, root)).unwrap();

    // 1. EMERGE_DEFAULT_OPTS parsing
    assert_eq!(cfg.emerge_defaults.jobs, Some(4));
    assert_eq!(cfg.emerge_defaults.load_average, Some(6.5));
    assert!(cfg.emerge_defaults.ask);
    assert!(cfg.emerge_defaults.verbose);
    assert!(cfg.emerge_defaults.with_bdeps);
    assert!(cfg.emerge_defaults.getbinpkg);
    assert!(cfg.emerge_defaults.buildpkg);
    assert!(cfg.emerge_defaults.quiet_build);

    // 2. INSTALL_MASK + FEATURES="noman nodoc"
    assert!(cfg.is_install_masked(Path::new("/usr/share/man/man1/rg.1")));
    assert!(cfg.is_install_masked(Path::new("/usr/share/doc/pkg/README")));
    assert!(cfg.is_install_masked(Path::new("/usr/share/gtk-doc/html/index.html")));
    assert!(cfg.is_install_masked(Path::new("/usr/lib64/libfoo.la")));
    assert!(!cfg.is_install_masked(Path::new("/usr/bin/rg")));

    // 3. ACCEPT_LICENSE + license_groups + package.license
    let free_cpv: Cpv = "app-misc/free-1.0".parse().unwrap();
    let prop_cpv: Cpv = "app-misc/prop-1.0".parse().unwrap();
    let empty_use = rmerge_config::EffectiveUse::default();
    assert!(cfg.is_license_accepted(
        &free_cpv,
        &Slot::default(),
        Some("gentoo"),
        "MIT",
        &empty_use
    ));
    assert!(!cfg.is_license_accepted(
        &free_cpv,
        &Slot::default(),
        Some("gentoo"),
        "Proprietary",
        &empty_use
    ));
    assert!(cfg.is_license_accepted(
        &prop_cpv,
        &Slot::default(),
        Some("gentoo"),
        "Proprietary",
        &empty_use
    ));

    // 4. thirdpartymirrors loaded from main repo profiles
    assert_eq!(
        cfg.thirdparty_mirrors.get("gnu").map(Vec::as_slice),
        Some(
            &[
                "https://ftpmirror.gnu.org/gnu".to_owned(),
                "https://ftp.gnu.org/gnu".to_owned(),
            ][..]
        )
    );
}

#[test]
fn make_conf_strict_order_layering_globals_and_binrepos_parity() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let profile = root.join("var/db/repos/gentoo/profiles/test");

    write(
        &root.join("usr/share/portage/config/make.globals"),
        "FEATURES=\"sandbox network-sandbox preserve-libs protect-owned parallel-fetch\"\n\
GENTOO_MIRRORS=\"http://distfiles.gentoo.org\"\n\
CONFIG_PROTECT=\"/etc\"\n\
CONFIG_PROTECT_MASK=\"/etc/env.d\"\n\
COLLISION_IGNORE=\"/lib/modules/*\"\n\
UNINSTALL_IGNORE=\"/lib/modules/*\"\n\
BINPKG_GPG_VERIFY_GPG_HOME=\"/etc/portage/gnupg\"\n",
    );
    write(
        &profile.join("make.defaults"),
        "ARCH=\"amd64\"\nLDFLAGS=\"-Wl,-O1 -Wl,--as-needed -Wl,-z,pack-relative-relocs\"\n",
    );
    write(
        &root.join("usr/share/portage/config/binrepos.conf"),
        "[DEFAULT]\nverify-signature = true\n",
    );
    write(
        &root.join("etc/portage/binrepos.conf/bin.conf"),
        "[first-bin]\n\
priority = 10\n\
sync-uri = https://distfiles.gentoo.org/releases/amd64/binpackages/23.0/x86-64/ https://mirrors.bfsu.edu.cn/gentoo/releases/amd64/binpackages/23.0/x86-64/\n\
\n\
[second-bin]\n\
priority = 10\n\
sync-uri = https://mirrors.ustc.edu.cn/gentoo/releases/amd64/binpackages/23.0/x86-64-v3/\n\
location = /var/cache/binhost/v3\n",
    );
    fs::create_dir_all(root.join("etc/portage")).unwrap();
    symlink(&profile, root.join("etc/portage/make.profile")).unwrap();
    write(
        &root.join("etc/portage/make.conf"),
        r#"COMMON_FLAGS="-O2 -march=native -pipe"
CFLAGS="${COMMON_FLAGS}"
LDFLAGS="${LDFLAGS} -Wl,-O1 -Wl,--as-needed"
EMERGE_DEFAULT_OPTS="--jobs=4 --load-average=16 --quiet-build=y"
EMERGE_DEFAULT_OPTS="--usepkg-exclude=dev-qt/* --getbinpkg-exclude=dev-qt/*"
FEATURES="nodoc noinfo noman parallel-fetch parallel-install -sandbox"
PORTAGE_TMPDIR="/var/tmp/portage"
LC_MESSAGES=C.UTF-8
GENTOO_MIRRORS="https://distfiles.gentoo.org/ https://mirrors.ustc.edu.cn/gentoo/ https://distfiles.gentoozh.org https://mirror.nyist.edu.cn/gentoo-zh"
PORTAGE_BINHOST="https://distfiles.gentoo.org/bin/ https://mirrors.sjtug.sjtu.edu.cn/gentoo/bin/"
FEATURES="${FEATURES} getbinpkg"
"#,
    );

    let cfg = PortageConfig::load(PortagePaths::new(root, root)).unwrap();

    // 1. GENTOO_MIRRORS preserves exact make.conf order verbatim (overrides make.globals)
    assert_eq!(
        cfg.gentoo_mirrors(),
        vec![
            "https://distfiles.gentoo.org/",
            "https://mirrors.ustc.edu.cn/gentoo/",
            "https://distfiles.gentoozh.org",
            "https://mirror.nyist.edu.cn/gentoo-zh",
        ]
    );

    // 2. Equal-priority binrepos and multi-URI sync-uri preserve exact configured order
    let repo_names: Vec<&str> = cfg.binrepos.keys().map(CompactString::as_str).collect();
    assert_eq!(repo_names[0], "first-bin");
    assert_eq!(repo_names[1], "second-bin");
    let first_bin = cfg.binrepos.get("first-bin").unwrap();
    assert!(first_bin.verify_signature);
    assert_eq!(
        first_bin.sync_uris,
        vec![
            "https://distfiles.gentoo.org/releases/amd64/binpackages/23.0/x86-64/",
            "https://mirrors.bfsu.edu.cn/gentoo/releases/amd64/binpackages/23.0/x86-64/",
        ]
    );

    // 3. Legacy PORTAGE_BINHOST preserves exact order
    let legacy = cfg.binrepos.get("portage-binhost-1").unwrap();
    assert_eq!(legacy.primary_uri(), "https://distfiles.gentoo.org/bin/");

    // 4. FEATURES layers make.globals + make.conf cleanly; `-sandbox` actually disables sandbox
    assert!(!cfg.has_feature("sandbox"));
    assert!(cfg.is_feature_disabled("sandbox"));
    assert!(cfg.has_feature("preserve-libs"));
    assert!(cfg.has_feature("protect-owned"));
    assert!(cfg.has_feature("getbinpkg"));
    assert!(cfg.has_feature("nodoc"));
    assert!(cfg.has_feature("parallel-fetch"));

    // 5. Same-file EMERGE_DEFAULT_OPTS overwrite matches Portage shell semantics
    assert_eq!(cfg.emerge_defaults.jobs, None);
    assert!(!cfg.emerge_defaults.quiet_build);
    assert_eq!(cfg.emerge_defaults.usepkg_exclude.len(), 1);
    assert_eq!(cfg.emerge_defaults.getbinpkg_exclude.len(), 1);

    // 6. LDFLAGS expands profile defaults, LC_MESSAGES & PORTAGE_TMPDIR match make.conf
    assert_eq!(
        cfg.var("LDFLAGS"),
        Some("-Wl,-O1 -Wl,--as-needed -Wl,-z,pack-relative-relocs -Wl,-O1 -Wl,--as-needed")
    );
    assert_eq!(cfg.var("LC_MESSAGES"), Some("C.UTF-8"));
    assert_eq!(cfg.tmpdir, Path::new("/var/tmp/portage"));
    assert!(cfg.is_collision_ignored(Path::new("/lib/modules/6.12/foo.ko")));
    assert!(cfg.is_uninstall_ignored(Path::new("/lib/modules/6.12/foo.ko")));
    assert_eq!(cfg.binpkg_gpg_dir(), Path::new("/etc/portage/gnupg"));
}
