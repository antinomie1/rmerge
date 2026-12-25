use std::fs;
use std::path::Path;

use rmerge_config::{PortageConfig, PortagePaths};
use rmerge_ebuild::EbuildRunner;
use rmerge_merge::{merge_image, unmerge_package};
use rmerge_pms::{Cpv, Eapi, Md5Cache, Slot};
use rmerge_repo::{EbuildRecord, Vdb};
use tempfile::tempdir;

fn write_file(path: &Path, content: &str) {
    if let Some(p) = path.parent() {
        fs::create_dir_all(p).unwrap();
    }
    fs::write(path, content).unwrap();
}

#[test]
fn full_ebuild_build_merge_config_protect_and_unmerge_lifecycle() {
    let root_dir = tempdir().unwrap();
    let root = root_dir.path();
    let repo_dir = root.join("var/db/repos/testrepo");

    // 1. Create minimal Portage config layout inside isolated temp root.
    write_file(
        &root.join("etc/portage/repos.conf/testrepo.conf"),
        &format!(
            "[DEFAULT]\nmain-repo = testrepo\n\n[testrepo]\nlocation = {}\n",
            repo_dir.display()
        ),
    );
    write_file(
        &root.join("etc/portage/make.conf"),
        &format!(
            "ACCEPT_KEYWORDS=\"amd64\"\nUSE=\"extra\"\nCONFIG_PROTECT=\"/etc\"\nPORTAGE_TMPDIR=\"{}\"\nDISTDIR=\"{}\"\nPKGDIR=\"{}\"\n",
            root.join("var/tmp").display(),
            root.join("var/cache/distfiles").display(),
            root.join("var/cache/binpkgs").display(),
        ),
    );

    // 2. Create a clean-room EAPI 8 ebuild exercising PMS helpers (`use`, `dobin`, `insinto`, `doins`, `dosym`).
    let ebuild_path = repo_dir.join("app-misc/hello/hello-1.0.ebuild");
    write_file(
        &ebuild_path,
        r#"EAPI=8
DESCRIPTION="Test hello package"
SLOT="0"
KEYWORDS="amd64"
IUSE="+extra"

src_unpack() {
    mkdir -p "${S}"
}

src_compile() {
    printf '#!/bin/sh\necho hello-v1\n' > "${S}/hello"
    if use extra; then
        printf 'extra=yes\n' > "${S}/hello.conf"
    else
        printf 'extra=no\n' > "${S}/hello.conf"
    fi
}

src_install() {
    dobin "${S}/hello"
    insinto /etc/hello
    doins "${S}/hello.conf"
    dosym hello /usr/bin/hello-link
}
"#,
    );

    let config = PortageConfig::load(PortagePaths::new(root, root)).unwrap();
    let vdb = Vdb::load(&config.paths.vdb_dir()).unwrap();
    let record = EbuildRecord {
        repo: "testrepo".into(),
        cpv: "app-misc/hello-1.0".parse::<Cpv>().unwrap(),
        meta: Md5Cache {
            eapi: Eapi::Eapi8,
            slot: Slot::default(),
            description: "Test hello package".to_owned(),
            keywords: vec!["amd64".into()],
            iuse: vec!["+extra".into()],
            ..Md5Cache::default()
        },
    };
    let eff_use = config.effective_use(
        &record.cpv,
        &record.meta.slot,
        Some("testrepo"),
        &record.meta.iuse,
        &record.meta.keywords,
    );
    assert!(eff_use.is_enabled("extra"));

    // 3. Build using clean-room Bash shim (disable re-exec sandbox inside cargo test binary).
    let mut runner = EbuildRunner::new(&config, &vdb);
    runner.enable_sandbox = false;
    let (dirs, env_bz2) = runner
        .build_package(&record, &repo_dir, &eff_use, &[], false)
        .unwrap();
    let log = fs::read_to_string(dirs.build_log_path()).unwrap_or_default();
    assert!(
        dirs.image.join("usr/bin/hello").is_file(),
        "missing usr/bin/hello; build.log:\n{log}"
    );
    assert!(dirs.image.join("etc/hello/hello.conf").is_file());
    assert!(env_bz2.len() > 4);

    // 4. Atomically merge into temp `${ROOT}` and verify Portage VDB files.
    let report = merge_image(
        &dirs.image,
        &record,
        Some(&ebuild_path),
        &eff_use,
        &env_bz2,
        None,
        &config,
        &vdb,
    )
    .unwrap();
    assert_eq!(report.counter, 1);
    assert!(root.join("usr/bin/hello").is_file());
    assert!(root.join("usr/bin/hello-link").is_symlink());
    assert_eq!(
        fs::read_to_string(root.join("etc/hello/hello.conf")).unwrap(),
        "extra=yes\n"
    );

    let vdb_pkg = root.join("var/db/pkg/app-misc/hello-1.0");
    for required_file in [
        "EAPI",
        "PF",
        "CATEGORY",
        "SLOT",
        "repository",
        "USE",
        "IUSE",
        "COUNTER",
        "SIZE",
        "BUILD_TIME",
        "CONTENTS",
        "environment.bz2",
        "hello-1.0.ebuild",
    ] {
        assert!(
            vdb_pkg.join(required_file).is_file(),
            "missing Portage VDB file {required_file}"
        );
    }

    // 5. Simulate user modifying `/etc/hello/hello.conf`, then re-merge -> verify CONFIG_PROTECT!
    fs::write(root.join("etc/hello/hello.conf"), "extra=user-edited\n").unwrap();
    let vdb2 = Vdb::load(&config.paths.vdb_dir()).unwrap();
    assert_eq!(vdb2.len(), 1);
    let installed = vdb2.get_cpv(&record.cpv).unwrap();
    let report2 = merge_image(
        &dirs.image,
        &record,
        Some(&ebuild_path),
        &eff_use,
        &env_bz2,
        Some(installed),
        &config,
        &vdb2,
    )
    .unwrap();
    assert_eq!(report2.protected_configs.len(), 1);
    assert!(root.join("etc/hello/._cfg0000_hello.conf").is_file());
    assert_eq!(
        fs::read_to_string(root.join("etc/hello/hello.conf")).unwrap(),
        "extra=user-edited\n"
    );

    // 6. Unmerge cleanly and verify files + VDB removal.
    let vdb3 = Vdb::load(&config.paths.vdb_dir()).unwrap();
    let installed3 = vdb3.get_cpv(&record.cpv).unwrap();
    let unmerge = unmerge_package(installed3, &config, &vdb3).unwrap();
    assert!(unmerge.removed_files >= 2);
    assert!(!root.join("usr/bin/hello").exists());
    assert!(!vdb_pkg.exists());

    dirs.cleanup().unwrap();
}

#[test]
fn merge_image_enforces_install_mask_and_omits_from_contents() {
    let root_dir = tempdir().unwrap();
    let root = root_dir.path();
    let img_dir = tempdir().unwrap();

    write_file(
        &root.join("etc/portage/make.conf"),
        "ACCEPT_KEYWORDS=\"amd64\"\nINSTALL_MASK=\"/usr/share/man /usr/share/doc\"\n",
    );
    write_file(&img_dir.path().join("usr/bin/tool"), "#!/bin/sh\necho ok\n");
    write_file(&img_dir.path().join("usr/share/man/man1/tool.1"), "manpage");
    write_file(&img_dir.path().join("usr/share/doc/tool/README"), "readme");

    let config = PortageConfig::load(PortagePaths::new(root, root)).unwrap();
    let vdb = Vdb::default();
    let record = EbuildRecord {
        repo: "gentoo".into(),
        cpv: "app-misc/tool-1.0".parse::<Cpv>().unwrap(),
        meta: Md5Cache {
            eapi: Eapi::Eapi8,
            slot: Slot::default(),
            ..Md5Cache::default()
        },
    };
    let eff_use = rmerge_config::EffectiveUse::default();

    merge_image(
        img_dir.path(),
        &record,
        None,
        &eff_use,
        &[],
        None,
        &config,
        &vdb,
    )
    .unwrap();

    assert!(root.join("usr/bin/tool").is_file());
    assert!(!root.join("usr/share/man").exists());
    assert!(!root.join("usr/share/doc").exists());

    let contents = fs::read_to_string(root.join("var/db/pkg/app-misc/tool-1.0/CONTENTS")).unwrap();
    assert!(contents.contains("/usr/bin/tool"));
    assert!(!contents.contains("/usr/share/man"));
    assert!(!contents.contains("/usr/share/doc"));
}

#[test]
fn ebuild_binary_pkg_ignores_non_archive_unpack_and_supports_newenvd_stdin() {
    let root_dir = tempdir().unwrap();
    let root = root_dir.path();
    let repo_dir = root.join("var/db/repos/testrepo");
    let dist_dir = root.join("var/cache/distfiles");

    write_file(
        &root.join("etc/portage/repos.conf/testrepo.conf"),
        &format!(
            "[DEFAULT]\nmain-repo = testrepo\n\n[testrepo]\nlocation = {}\n",
            repo_dir.display()
        ),
    );
    write_file(
        &root.join("etc/portage/make.conf"),
        &format!(
            "ARCH=\"amd64\"\nACCEPT_KEYWORDS=\"amd64\"\nPORTAGE_TMPDIR=\"{}\"\nDISTDIR=\"{}\"\nPKGDIR=\"{}\"\n",
            root.join("var/tmp").display(),
            dist_dir.display(),
            root.join("var/cache/binpkgs").display(),
        ),
    );
    write_file(&dist_dir.join("rawbin-1.0-amd64"), "#!/bin/sh\necho raw\n");
    write_file(&dist_dir.join("rawbin-1.0-LICENSE"), "BSD-2\n");

    let ebuild_path = repo_dir.join("app-misc/rawbin/rawbin-1.0.ebuild");
    write_file(
        &ebuild_path,
        r#"EAPI=8
DESCRIPTION="Raw prebuilt binary with default unpack/configure/compile"
SLOT="0"
KEYWORDS="amd64"
S="${WORKDIR}"

src_install() {
    newbin "${DISTDIR}/${P}-${ARCH}" rawbin
    newdoc "${DISTDIR}/${P}-LICENSE" LICENSE
    newenvd - 50rawbin <<<"RAWBIN_ENABLED=1"
}
"#,
    );

    let config = PortageConfig::load(PortagePaths::new(root, root)).unwrap();
    let vdb = Vdb::default();
    let record = EbuildRecord {
        repo: "testrepo".into(),
        cpv: "app-misc/rawbin-1.0".parse::<Cpv>().unwrap(),
        meta: Md5Cache {
            eapi: Eapi::Eapi8,
            slot: Slot::default(),
            keywords: vec!["amd64".into()],
            ..Md5Cache::default()
        },
    };
    let eff_use = rmerge_config::EffectiveUse::default();
    let mut runner = EbuildRunner::new(&config, &vdb);
    runner.enable_sandbox = false;
    let distfiles = vec![
        "rawbin-1.0-amd64".to_owned(),
        "rawbin-1.0-LICENSE".to_owned(),
    ];
    let (dirs, _env) = runner
        .build_package(&record, &repo_dir, &eff_use, &distfiles, false)
        .unwrap();

    assert!(dirs.image.join("usr/bin/rawbin").is_file());
    assert!(
        dirs.image
            .join("usr/share/doc/rawbin-1.0/LICENSE")
            .is_file()
    );
    assert_eq!(
        fs::read_to_string(dirs.image.join("etc/env.d/50rawbin")).unwrap(),
        "RAWBIN_ENABLED=1\n"
    );
    dirs.cleanup().unwrap();
}

#[test]
fn make_conf_minus_sandbox_and_lc_messages_and_collision_uninstall_ignore() {
    let root_dir = tempdir().unwrap();
    let root = root_dir.path();
    let repo_dir = root.join("var/db/repos/testrepo");

    write_file(
        &root.join("etc/portage/repos.conf/testrepo.conf"),
        &format!(
            "[DEFAULT]\nmain-repo = testrepo\n\n[testrepo]\nlocation = {}\n",
            repo_dir.display()
        ),
    );
    write_file(
        &root.join("etc/portage/make.conf"),
        &format!(
            "ARCH=\"amd64\"\nACCEPT_KEYWORDS=\"amd64\"\nFEATURES=\"collision-protect -sandbox\"\nCOLLISION_IGNORE=\"/lib/modules/*\"\nUNINSTALL_IGNORE=\"/lib/modules/*\"\nLC_MESSAGES=C.UTF-8\nPORTAGE_TMPDIR=\"{}\"\nDISTDIR=\"{}\"\nPKGDIR=\"{}\"\n",
            root.join("var/tmp").display(),
            root.join("var/cache/distfiles").display(),
            root.join("var/cache/binpkgs").display(),
        ),
    );
    // Pre-existing unowned file under `/lib/modules/` must be ignored by COLLISION_IGNORE.
    write_file(&root.join("lib/modules/6.12/keep.ko"), "existing-mod");

    let ebuild_path = repo_dir.join("app-misc/envcheck/envcheck-1.0.ebuild");
    write_file(
        &ebuild_path,
        r#"EAPI=8
SLOT="0"
KEYWORDS="amd64"
S="${WORKDIR}"
src_install() {
    insinto /etc
    newins - lc_seen <<<"${LC_MESSAGES}"
    insinto /lib/modules/6.12
    newins - keep.ko <<<"new-mod"
}
"#,
    );

    let config = PortageConfig::load(PortagePaths::new(root, root)).unwrap();
    let vdb = Vdb::default();
    let runner = EbuildRunner::new(&config, &vdb);
    // `FEATURES="-sandbox"` MUST disable sandbox automatically!
    assert!(!runner.enable_sandbox);

    let record = EbuildRecord {
        repo: "testrepo".into(),
        cpv: "app-misc/envcheck-1.0".parse::<Cpv>().unwrap(),
        meta: Md5Cache {
            eapi: Eapi::Eapi8,
            slot: Slot::default(),
            keywords: vec!["amd64".into()],
            ..Md5Cache::default()
        },
    };
    let eff_use = rmerge_config::EffectiveUse::default();
    let (dirs, env_bz2) = runner
        .build_package(&record, &repo_dir, &eff_use, &[], false)
        .unwrap();
    assert_eq!(
        fs::read_to_string(dirs.image.join("etc/lc_seen")).unwrap(),
        "C.UTF-8\n"
    );

    merge_image(
        &dirs.image,
        &record,
        Some(&ebuild_path),
        &eff_use,
        &env_bz2,
        None,
        &config,
        &vdb,
    )
    .unwrap();
    assert!(root.join("lib/modules/6.12/keep.ko").is_file());

    // Unmerge must respect UNINSTALL_IGNORE and keep `/lib/modules/6.12/keep.ko`!
    let vdb2 = Vdb::load(&config.paths.vdb_dir()).unwrap();
    let installed = vdb2.get_cpv(&record.cpv).unwrap();
    unmerge_package(installed, &config, &vdb2).unwrap();
    assert!(root.join("lib/modules/6.12/keep.ko").is_file());
    assert!(!root.join("etc/lc_seen").exists());
    dirs.cleanup().unwrap();
}

#[test]
fn pms_ver_rs_ver_cut_readonly_eclass_vars_and_cbuild_parity() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let repo_dir = root.join("var/db/repos/testrepo");

    write_file(
        &root.join("etc/portage/repos.conf/testrepo.conf"),
        &format!(
            "[DEFAULT]\nmain-repo = testrepo\n\n[testrepo]\nlocation = {}\n",
            repo_dir.display()
        ),
    );
    write_file(
        &root.join("etc/portage/make.conf"),
        &format!(
            "ACCEPT_KEYWORDS=\"amd64\"\nFEATURES=\"-sandbox\"\nCHOST=\"x86_64-pc-linux-gnu\"\nPORTAGE_TMPDIR=\"{}\"\nDISTDIR=\"{}\"\n",
            root.join("var/tmp").display(),
            root.join("var/cache/distfiles").display(),
        ),
    );
    write_file(
        &repo_dir.join("eclass/dummy-ml.eclass"),
        r#"if [[ -z ${_DUMMY_ML_ECLASS} ]]; then
_DUMMY_ML_ECLASS=1
_DUMMY_ML_FLAGS=( abi_x86_64:amd64 abi_x86_32:x86 )
readonly _DUMMY_ML_FLAGS
GNOME_PV="$(ver_rs 1- .)"
S="${WORKDIR}/${PN}-${GNOME_PV}"
fi
"#,
    );

    let ebuild_path = repo_dir.join("x11-libs/verdemo/verdemo-0.8.9.ebuild");
    write_file(
        &ebuild_path,
        r#"EAPI=8
inherit dummy-ml

src_unpack() {
    mkdir -p "${WORKDIR}/verdemo-0.8.9"
}

src_configure() {
    [[ "${S}" == "${WORKDIR}/verdemo-0.8.9" ]] || die -n "bad S: ${S}"
    [[ "$(ver_rs 1- .)" == "0.8.9" ]] || die -n "bad ver_rs default"
    [[ "$(ver_rs 1- . 46_beta)" == "46.beta" ]] || die -n "bad ver_rs gnome"
    [[ "$(ver_rs 1 - 2 _ 1.2.3)" == "1-2_3" ]] || die -n "bad ver_rs multi"
    [[ "$(ver_rs 0 x 1.2)" == "1.2" ]] || die -n "ver_rs must not replace empty leading sep"
    [[ "$(ver_cut 1-2)" == "0.8" ]] || die -n "bad ver_cut 1-2"
    [[ "$(ver_cut 1-3 1.2_alpha3)" == "1.2_alpha" ]] || die -n "ver_cut must keep orig seps"
    [[ "$(ver_cut 1-2 1a2)" == "1a" ]] || die -n "ver_cut must keep empty sep"
    [[ "${#_DUMMY_ML_FLAGS[@]}" -eq 2 ]] || die -n "readonly eclass array lost across phases"
    [[ "${CBUILD}" == "x86_64-pc-linux-gnu" ]] || die -n "missing CBUILD: ${CBUILD}"
    nonfatal die -n "expected nonfatal failure" && die "nonfatal die -n must return 1"
    return 0
}

src_install() {
    insinto /etc
    newins - vercheck.txt <<<"${CBUILD}|${_DUMMY_ML_FLAGS[0]}|$(ver_rs 1- .)"
}
"#,
    );

    let config = PortageConfig::load(PortagePaths::new(root, root)).unwrap();
    let vdb = Vdb::default();
    let runner = EbuildRunner::new(&config, &vdb);
    let record = EbuildRecord {
        repo: "testrepo".into(),
        cpv: "x11-libs/verdemo-0.8.9".parse::<Cpv>().unwrap(),
        meta: Md5Cache {
            eapi: Eapi::Eapi8,
            slot: Slot::default(),
            keywords: vec!["amd64".into()],
            ..Md5Cache::default()
        },
    };
    let eff_use = rmerge_config::EffectiveUse::default();
    let (dirs, _) = runner
        .build_package(&record, &repo_dir, &eff_use, &[], false)
        .unwrap();
    assert_eq!(
        fs::read_to_string(dirs.image.join("etc/vercheck.txt")).unwrap(),
        "x86_64-pc-linux-gnu|abi_x86_64:amd64|0.8.9\n"
    );
    dirs.cleanup().unwrap();
}

#[test]
fn pms_eapi8_eapi9_helpers_domo_doman_eapply_dosym_fperms_and_vdb_subslot_binding() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempdir().unwrap();
    let root = dir.path();
    let repo_dir = root.join("var/db/repos/testrepo");

    write_file(
        &root.join("etc/portage/repos.conf/testrepo.conf"),
        &format!(
            "[DEFAULT]\nmain-repo = testrepo\n\n[testrepo]\nlocation = {}\n",
            repo_dir.display()
        ),
    );
    write_file(
        &root.join("etc/portage/make.conf"),
        &format!(
            "ACCEPT_KEYWORDS=\"amd64\"\nFEATURES=\"-sandbox\"\nPORTAGE_TMPDIR=\"{}\"\nDISTDIR=\"{}\"\n",
            root.join("var/tmp").display(),
            root.join("var/cache/distfiles").display(),
        ),
    );
    write_file(
        &repo_dir.join("eclass/extra-flag.eclass"),
        "IUSE=\"from-eclass\"\n",
    );

    let ebuild_path = repo_dir.join("app-misc/pmsfull/pmsfull-2.0.ebuild");
    write_file(
        &ebuild_path,
        r##"EAPI=9
inherit extra-flag
SLOT="0"
IUSE="+local-flag"
RESTRICT="test"
RDEPEND="dev-libs/foo:="

src_unpack() {
    mkdir -p "${S}/docs/html" "${S}/po"
    printf 'hello world\n' > "${S}/greeting.txt"
    cat > "${S}/fix.patch" <<'EOF'
--- greeting.txt
+++ greeting.txt
@@ -1 +1 @@
-hello world
+hello pms
EOF
    printf 'mo-data' > "${S}/po/de.mo"
    printf 'man-data' > "${S}/pmsfull.1.gz"
    printf 'de-man' > "${S}/pmsfull.de.1"
    printf 'readme' > "${S}/README.md"
    printf '<html>ok</html>' > "${S}/docs/html/index.html"
    printf 'lib-bytes' > "${S}/libdemo.so.1"
    ln -s libdemo.so.1 "${S}/libdemo.so"
}

src_prepare() {
    eapply -p0 "${S}/fix.patch"
    eapply_user
}

src_configure() {
    # PMS EAPI 7+: D/ED/ROOT MUST NOT end with trailing slash
    [[ "${D}" != */ ]] || die "EAPI 9 D must not have trailing slash: ${D}"
    [[ "${ROOT}" != */ ]] || die "EAPI 9 ROOT must not have trailing slash: ${ROOT}"
    # Eclass IUSE accumulation works with in_iuse
    in_iuse from-eclass || die "eclass IUSE missing from in_iuse"
    in_iuse local-flag || die "ebuild IUSE missing from in_iuse"
    [[ "$(usev local-flag CUSTOM_OUT)" == "CUSTOM_OUT" ]] || die "EAPI 8 usev 2-arg failed"
    [[ "$(use_with local-flag feat '')" == "--with-feat=" ]] || die "EAPI 4+ use_with empty arg failed"
    [[ "$(hasv b a b c)" == "b" ]] || die "hasv failed"
    addread /dev/null
    addwrite "${T}"
    adddeny /nonexistent
    addpredict /dev/null
    edo true
    true | true
    pipestatus -v >/dev/null || die "pipestatus failed"
}

src_test() {
    die "RESTRICT=test must skip src_test"
}

src_install() {
    domo "${S}/po/de.mo"
    doman "${S}/pmsfull.1.gz" "${S}/pmsfull.de.1"
    newheader - pmsfull.h <<<"#define PMS 9"
    dolib.so "${S}/libdemo.so.1" "${S}/libdemo.so"
    dosym -r /usr/bin/future-target /usr/sbin/rel-link
    insinto /etc/pmsfull
    doins "${S}/greeting.txt"
    fperms -R u=rwX,g=rX,o= /etc/pmsfull
    DOCS=( README.md )
    HTML_DOCS=( docs/html/index.html )
    einstalldocs
    docompress -x /usr/share/doc/${PF}/README.md
    dostrip -x /usr/lib64/libdemo.so.1
}
"##,
    );

    let config = PortageConfig::load(PortagePaths::new(root, root)).unwrap();
    // Seed VDB with `dev-libs/foo-1.0` in `SLOT="0/5"` so `write_vdb_atomic` binds `dev-libs/foo:=` -> `:0/5=`.
    let foo_vdb = rmerge_repo::InstalledPkg {
        cpv: "dev-libs/foo-1.0".parse().unwrap(),
        eapi: Eapi::Eapi8,
        slot: "0/5".parse().unwrap(),
        repository: "testrepo".into(),
        use_flags: std::collections::HashSet::default(),
        iuse: Vec::new(),
        rdepend: String::new(),
        pdepend: String::new(),
        bdepend: String::new(),
        idepend: String::new(),
        depend: String::new(),
        description: String::new(),
        counter: 1,
        build_id: None,
        size: 10,
        build_time: 0,
        needed_elf2: Vec::new(),
        provides: String::new(),
        requires: String::new(),
        vdb_dir: root.join("var/db/pkg/dev-libs/foo-1.0"),
    };
    let vdb = Vdb::from_packages(vec![foo_vdb]);
    let runner = EbuildRunner::new(&config, &vdb);

    let record = EbuildRecord {
        repo: "testrepo".into(),
        cpv: "app-misc/pmsfull-2.0".parse::<Cpv>().unwrap(),
        meta: Md5Cache {
            eapi: Eapi::Eapi9,
            slot: Slot::default(),
            keywords: vec!["amd64".into()],
            iuse: vec!["from-eclass".into(), "+local-flag".into()],
            restrict: "test".to_owned(),
            rdepend: "dev-libs/foo:=".to_owned(),
            ..Md5Cache::default()
        },
    };
    let mut eff_use = rmerge_config::EffectiveUse::default();
    eff_use.enabled.insert("local-flag".into());

    // Pass `run_tests = true` to verify `RESTRICT="test"` skips `src_test`!
    let (dirs, env_bz2) = runner
        .build_package(&record, &repo_dir, &eff_use, &[], true)
        .unwrap();

    // Verify all PMS helpers produced exact expected image layout
    assert_eq!(
        fs::read_to_string(dirs.image.join("etc/pmsfull/greeting.txt")).unwrap(),
        "hello pms\n"
    );
    assert_eq!(
        fs::metadata(dirs.image.join("etc/pmsfull/greeting.txt"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o640
    );
    assert!(
        dirs.image
            .join("usr/share/locale/de/LC_MESSAGES/pmsfull.mo")
            .is_file()
    );
    assert!(dirs.image.join("usr/share/man/man1/pmsfull.1.gz").is_file());
    assert!(dirs.image.join("usr/share/man/de/man1/pmsfull.1").is_file());
    assert_eq!(
        fs::read_to_string(dirs.image.join("usr/include/pmsfull.h")).unwrap(),
        "#define PMS 9\n"
    );
    assert!(
        fs::symlink_metadata(dirs.image.join("usr/lib64/libdemo.so"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(
        fs::read_link(dirs.image.join("usr/sbin/rel-link")).unwrap(),
        std::path::PathBuf::from("../bin/future-target")
    );
    assert!(
        dirs.image
            .join("usr/share/doc/pmsfull-2.0/README.md")
            .is_file()
    );
    assert!(
        dirs.image
            .join("usr/share/doc/pmsfull-2.0/html/index.html")
            .is_file()
    );
    assert!(
        fs::read_to_string(dirs.temp.join("rmerge.docompress"))
            .unwrap()
            .contains("exclude /usr/share/doc/pmsfull-2.0/README.md")
    );

    // Merge and verify VDB `RDEPEND` bound `dev-libs/foo:=` to `dev-libs/foo:0/5=`!
    merge_image(
        &dirs.image,
        &record,
        Some(&ebuild_path),
        &eff_use,
        &env_bz2,
        None,
        &config,
        &vdb,
    )
    .unwrap();
    assert_eq!(
        fs::read_to_string(root.join("var/db/pkg/app-misc/pmsfull-2.0/RDEPEND"))
            .unwrap()
            .trim(),
        "dev-libs/foo:0/5="
    );
    dirs.cleanup().unwrap();
}
