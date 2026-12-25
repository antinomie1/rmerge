use rmerge_config::{PortageConfig, PortagePaths};
use rmerge_pms::{Atom, Cpv, Eapi, Md5Cache, Slot};
use rmerge_repo::{EbuildRecord, InstalledPkg, RepoIndex, Vdb, WorldFile};
use rmerge_solver::{ActionKind, SolveOptions, compute_depclean, resolve};
use rustc_hash::FxHashSet;
use std::fs;
use std::path::PathBuf;
use tempfile::tempdir;

fn make_record(
    cpv_str: &str,
    slot: &str,
    rdepend: &str,
    iuse: &[&str],
    required_use: &str,
) -> EbuildRecord {
    EbuildRecord {
        repo: "gentoo".into(),
        cpv: cpv_str.parse::<Cpv>().unwrap(),
        meta: Md5Cache {
            eapi: Eapi::Eapi8,
            slot: slot.parse::<Slot>().unwrap(),
            keywords: vec!["amd64".into()],
            iuse: iuse.iter().map(|&s| s.into()).collect(),
            rdepend: rdepend.to_owned(),
            required_use: required_use.to_owned(),
            ..Md5Cache::default()
        },
    }
}

fn empty_config() -> (tempfile::TempDir, PortageConfig) {
    let dir = tempdir().unwrap();
    let cfg = PortageConfig::load(PortagePaths::new(dir.path(), dir.path())).unwrap();
    (dir, cfg)
}

#[test]
fn pubgrub_solves_transitive_and_multi_slot() {
    let (_dir, cfg) = empty_config();
    let records = vec![
        make_record("dev-libs/liba-1.0", "0", "", &[], ""),
        make_record("dev-libs/liba-2.0", "0", "", &[], ""),
        make_record("dev-lang/py-3.12.1", "3.12", "", &[], ""),
        make_record("dev-lang/py-3.13.0", "3.13", "", &[], ""),
        make_record(
            "app-misc/tool-1.0",
            "0",
            "<dev-libs/liba-2.0 dev-lang/py:3.12 dev-lang/py:3.13",
            &[],
            "",
        ),
    ];
    let index = RepoIndex::from_records(records, &cfg);
    let vdb = Vdb::default();
    let targets = vec!["app-misc/tool".parse::<Atom>().unwrap()];

    let plan = resolve(&targets, &cfg, &index, &vdb, &SolveOptions::default()).unwrap();
    assert_eq!(plan.actions.len(), 4);
    // Dependencies must come before `app-misc/tool-1.0`
    assert_eq!(
        plan.actions.last().unwrap().cpv.to_string(),
        "app-misc/tool-1.0"
    );
    assert!(
        plan.actions
            .iter()
            .any(|a| a.cpv.to_string() == "dev-libs/liba-1.0")
    );
    assert!(
        plan.actions
            .iter()
            .any(|a| a.cpv.to_string() == "dev-lang/py-3.12.1")
    );
    assert!(
        plan.actions
            .iter()
            .any(|a| a.cpv.to_string() == "dev-lang/py-3.13.0")
    );
    assert!(plan.actions.iter().all(|a| a.kind == ActionKind::New));
}

#[test]
fn pubgrub_reports_unsatisfiable_version_conflict() {
    let (_dir, cfg) = empty_config();
    let records = vec![
        make_record("dev-libs/foo-1.0", "0", "", &[], ""),
        make_record("dev-libs/foo-2.0", "0", "", &[], ""),
        make_record("app-misc/a-1.0", "0", "<dev-libs/foo-2.0", &[], ""),
        make_record("app-misc/b-1.0", "0", ">=dev-libs/foo-2.0", &[], ""),
    ];
    let index = RepoIndex::from_records(records, &cfg);
    let vdb = Vdb::default();
    let targets = vec![
        "app-misc/a".parse::<Atom>().unwrap(),
        "app-misc/b".parse::<Atom>().unwrap(),
    ];

    let err = resolve(&targets, &cfg, &index, &vdb, &SolveOptions::default()).unwrap_err();
    assert!(err.to_string().contains("dependency conflict"));
}

#[test]
fn pubgrub_respects_required_use_and_depclean() {
    let (_dir, cfg) = empty_config();
    let records = vec![
        make_record("app-misc/strict-1.0", "0", "", &["+a", "+b"], "^^ ( a b )"),
        make_record("app-misc/strict-2.0", "0", "", &["+a", "b"], "^^ ( a b )"),
    ];
    let index = RepoIndex::from_records(records, &cfg);
    let vdb = Vdb::default();
    let targets = vec!["app-misc/strict".parse::<Atom>().unwrap()];

    // Version 2.0 satisfies `^^ ( a b )` while 1.0 violates it.
    let plan = resolve(&targets, &cfg, &index, &vdb, &SolveOptions::default()).unwrap();
    assert_eq!(plan.actions.len(), 1);
    assert_eq!(plan.actions[0].cpv.to_string(), "app-misc/strict-2.0");

    // Verify depclean marks orphan packages as removable while keeping world + deps.
    let inst_vdb = Vdb::from_packages(vec![
        InstalledPkg {
            cpv: "app-misc/root-1.0".parse().unwrap(),
            eapi: Eapi::Eapi8,
            slot: Slot::default(),
            repository: "gentoo".into(),
            use_flags: FxHashSet::default(),
            iuse: Vec::new(),
            rdepend: "dev-libs/kept".to_owned(),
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
            vdb_dir: PathBuf::new(),
        },
        InstalledPkg {
            cpv: "dev-libs/kept-1.0".parse().unwrap(),
            eapi: Eapi::Eapi8,
            slot: Slot::default(),
            repository: "gentoo".into(),
            use_flags: FxHashSet::default(),
            iuse: Vec::new(),
            rdepend: String::new(),
            pdepend: String::new(),
            bdepend: String::new(),
            idepend: String::new(),
            depend: String::new(),
            description: String::new(),
            counter: 2,
            build_id: None,
            size: 10,
            build_time: 0,
            needed_elf2: Vec::new(),
            provides: String::new(),
            requires: String::new(),
            vdb_dir: PathBuf::new(),
        },
        InstalledPkg {
            cpv: "dev-libs/orphan-1.0".parse().unwrap(),
            eapi: Eapi::Eapi8,
            slot: Slot::default(),
            repository: "gentoo".into(),
            use_flags: FxHashSet::default(),
            iuse: Vec::new(),
            rdepend: String::new(),
            pdepend: String::new(),
            bdepend: String::new(),
            idepend: String::new(),
            depend: String::new(),
            description: String::new(),
            counter: 3,
            build_id: None,
            size: 10,
            build_time: 0,
            needed_elf2: Vec::new(),
            provides: String::new(),
            requires: String::new(),
            vdb_dir: PathBuf::new(),
        },
    ]);
    let mut world = WorldFile::default();
    world.add("app-misc/root");
    let clean = compute_depclean(&cfg, &inst_vdb, &world);
    assert_eq!(clean.protected_count, 2);
    assert_eq!(clean.removable.len(), 1);
    assert_eq!(clean.removable[0].to_string(), "dev-libs/orphan-1.0");
}

#[test]
fn skips_newuse_rebuild_when_installed_rdep_conflicts() {
    let (_dir, cfg) = empty_config();
    // Ebuild would turn off `X`, but already-installed `gui-libs/gtk` requires `vulkan-loader[X]`.
    let records = vec![
        make_record(
            "media-libs/vulkan-loader-1.4",
            "0",
            "",
            &["X", "+wayland"],
            "",
        ),
        make_record(
            "gui-libs/gtk-4.0",
            "4",
            "media-libs/vulkan-loader[X,wayland]",
            &["+X"],
            "",
        ),
    ];
    let index = RepoIndex::from_records(records, &cfg);

    let mut vk_use = FxHashSet::default();
    vk_use.insert("X".into());
    vk_use.insert("wayland".into());

    let mut gtk_use = FxHashSet::default();
    gtk_use.insert("X".into());

    let vdb = Vdb::from_packages(vec![
        InstalledPkg {
            cpv: "media-libs/vulkan-loader-1.4".parse().unwrap(),
            eapi: Eapi::Eapi8,
            slot: Slot::default(),
            repository: "gentoo".into(),
            use_flags: vk_use,
            iuse: vec!["X".into(), "+wayland".into()],
            rdepend: String::new(),
            pdepend: String::new(),
            bdepend: String::new(),
            idepend: String::new(),
            depend: String::new(),
            description: String::new(),
            counter: 1,
            build_id: None,
            size: 100,
            build_time: 0,
            needed_elf2: Vec::new(),
            provides: String::new(),
            requires: String::new(),
            vdb_dir: PathBuf::new(),
        },
        InstalledPkg {
            cpv: "gui-libs/gtk-4.0".parse().unwrap(),
            eapi: Eapi::Eapi8,
            slot: "4".parse().unwrap(),
            repository: "gentoo".into(),
            use_flags: gtk_use,
            iuse: vec!["+X".into()],
            rdepend: "media-libs/vulkan-loader[X,wayland]".to_owned(),
            pdepend: String::new(),
            bdepend: String::new(),
            idepend: String::new(),
            depend: String::new(),
            description: String::new(),
            counter: 2,
            build_id: None,
            size: 100,
            build_time: 0,
            needed_elf2: Vec::new(),
            provides: String::new(),
            requires: String::new(),
            vdb_dir: PathBuf::new(),
        },
    ]);

    let opts = SolveOptions {
        update: true,
        deep: true,
        newuse: true,
        ..SolveOptions::default()
    };
    let targets = vec![
        "media-libs/vulkan-loader".parse::<Atom>().unwrap(),
        "gui-libs/gtk".parse::<Atom>().unwrap(),
    ];

    let plan = resolve(&targets, &cfg, &index, &vdb, &opts).unwrap();
    assert!(plan.actions.is_empty());
    assert_eq!(plan.skipped_conflicts.len(), 1);
    assert_eq!(
        plan.skipped_conflicts[0].candidate.to_string(),
        "media-libs/vulkan-loader-1.4"
    );
    assert_eq!(
        plan.skipped_conflicts[0].required_by.to_string(),
        "gui-libs/gtk-4.0"
    );
}

#[test]
fn conflict_report_diagnoses_missing_use_and_required_use() {
    let (_dir, cfg) = empty_config();
    let records = vec![
        make_record(
            "kde-plasma/plasma-desktop-6.7.6",
            "6",
            "dev-qt/qtbase[X] media-libs/libcanberra",
            &[],
            "",
        ),
        make_record("dev-qt/qtbase-6.12.1", "6", "", &["X"], ""),
        make_record(
            "media-libs/libcanberra-0.30",
            "0",
            "",
            &["+udev", "alsa"],
            "udev? ( alsa )",
        ),
    ];
    let index = RepoIndex::from_records(records, &cfg);
    let vdb = Vdb::default();
    let target: Atom = "kde-plasma/plasma-desktop".parse().unwrap();

    let err = resolve(&[target], &cfg, &index, &vdb, &SolveOptions::default()).unwrap_err();
    let rmerge_solver::SolverError::Conflict(report) = err else {
        panic!("expected structured Conflict report, got {err:?}");
    };
    assert!(
        report
            .use_changes
            .iter()
            .any(|u| u.cpv.key() == "dev-qt/qtbase" && u.enable.iter().any(|f| f == "X")),
        "expected USE change suggestion for dev-qt/qtbase[X], got: {:?}",
        report.use_changes
    );
    assert!(
        report
            .required_use_violations
            .iter()
            .any(|v| v.cpv.key() == "media-libs/libcanberra"),
        "expected REQUIRED_USE violation for media-libs/libcanberra, got: {:?}",
        report.required_use_violations
    );
}

#[test]
fn solver_enforces_accept_license_and_suggests_package_license() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join("etc/portage")).unwrap();
    std::fs::write(
        root.join("etc/portage/make.conf"),
        "ACCEPT_KEYWORDS=\"amd64\"\nACCEPT_LICENSE=\"-* MIT\"\n",
    )
    .unwrap();
    let cfg = PortageConfig::load(PortagePaths::new(root, root)).unwrap();

    let mut rec = make_record("app-misc/proprietary-1.0", "0", "", &[], "");
    rec.meta.license = "Proprietary".to_owned();
    let index = RepoIndex::from_records(vec![rec], &cfg);
    let vdb = Vdb::default();
    let target: Atom = "app-misc/proprietary".parse().unwrap();

    let err = resolve(&[target], &cfg, &index, &vdb, &SolveOptions::default()).unwrap_err();
    match err {
        rmerge_solver::SolverError::AllMasked { suggestions, .. } => {
            assert_eq!(suggestions.len(), 1);
            assert_eq!(suggestions[0].kind, rmerge_solver::SuggestionKind::License);
            assert!(suggestions[0].detail.contains("Proprietary"));
        }
        other => panic!("expected AllMasked with License suggestion, got {other:?}"),
    }
}

#[test]
fn targeted_depclean_blocks_needed_deps_and_allows_unneeded_and_co_removal() {
    let (_dir, cfg) = empty_config();
    let mk_pkg = |cpv: &str, rdepend: &str| InstalledPkg {
        cpv: cpv.parse().unwrap(),
        eapi: Eapi::Eapi8,
        slot: Slot::default(),
        repository: "gentoo".into(),
        use_flags: FxHashSet::default(),
        iuse: Vec::new(),
        rdepend: rdepend.to_owned(),
        pdepend: String::new(),
        bdepend: String::new(),
        idepend: String::new(),
        depend: String::new(),
        description: String::new(),
        counter: 1,
        build_id: None,
        size: 100,
        build_time: 0,
        needed_elf2: Vec::new(),
        provides: String::new(),
        requires: String::new(),
        vdb_dir: PathBuf::new(),
    };

    let vdb = Vdb::from_packages(vec![
        mk_pkg("app-misc/jq-1.8.2", "dev-libs/oniguruma"),
        mk_pkg("dev-libs/oniguruma-6.9.10", ""),
    ]);

    // 1. Single-package depclean on `oniguruma` MUST be blocked because `jq` requires it.
    let plan_blocked = rmerge_solver::compute_depclean_targets(
        &cfg,
        &vdb,
        &["dev-libs/oniguruma".parse().unwrap()],
    );
    assert_eq!(plan_blocked.removable.len(), 0);
    assert_eq!(plan_blocked.blocked.len(), 1);
    assert_eq!(
        plan_blocked.blocked[0].target.to_string(),
        "dev-libs/oniguruma-6.9.10"
    );
    assert_eq!(plan_blocked.blocked[0].needed_by[0].0, "app-misc/jq-1.8.2");

    // 2. Single-package depclean on `jq` cascades to its exclusive orphaned dep `oniguruma`,
    //    ordered dependent-first (`jq` before `oniguruma`).
    let plan_ok =
        rmerge_solver::compute_depclean_targets(&cfg, &vdb, &["app-misc/jq".parse().unwrap()]);
    assert_eq!(plan_ok.removable.len(), 2);
    assert_eq!(plan_ok.removable[0].to_string(), "app-misc/jq-1.8.2");
    assert_eq!(
        plan_ok.removable[1].to_string(),
        "dev-libs/oniguruma-6.9.10"
    );
    assert_eq!(plan_ok.blocked.len(), 0);

    // 3. When `oniguruma` is explicitly in `@world`, `depclean jq` removes ONLY `jq`.
    let mut world = WorldFile::default();
    world.add("app-misc/jq");
    world.add("dev-libs/oniguruma");
    let plan_world = rmerge_solver::compute_depclean_targets_with_opts(
        &cfg,
        &vdb,
        &world,
        &["app-misc/jq".parse().unwrap()],
        &rmerge_solver::DepcleanOptions::default(),
    );
    assert_eq!(plan_world.removable.len(), 1);
    assert_eq!(plan_world.removable[0].to_string(), "app-misc/jq-1.8.2");

    // 4. When another package `app-misc/other` also needs `oniguruma`, `depclean jq` keeps `oniguruma`.
    let vdb_shared = Vdb::from_packages(vec![
        mk_pkg("app-misc/jq-1.8.2", "dev-libs/oniguruma"),
        mk_pkg("app-misc/other-1.0", "dev-libs/oniguruma"),
        mk_pkg("dev-libs/oniguruma-6.9.10", ""),
    ]);
    let plan_shared = rmerge_solver::compute_depclean_targets(
        &cfg,
        &vdb_shared,
        &["app-misc/jq".parse().unwrap()],
    );
    assert_eq!(plan_shared.removable.len(), 1);
    assert_eq!(plan_shared.removable[0].to_string(), "app-misc/jq-1.8.2");

    // 5. `--exclude` protects matching atoms from depclean.
    let plan_excl = rmerge_solver::compute_depclean_targets_with_opts(
        &cfg,
        &vdb,
        &WorldFile::default(),
        &["app-misc/jq".parse().unwrap()],
        &rmerge_solver::DepcleanOptions {
            with_bdeps: true,
            exclude: vec!["dev-libs/oniguruma".parse().unwrap()],
        },
    );
    assert_eq!(plan_excl.removable.len(), 1);
    assert_eq!(plan_excl.removable[0].to_string(), "app-misc/jq-1.8.2");

    // 6. Co-removal `rmerge -c app-misc/jq dev-libs/oniguruma` removes BOTH cleanly!
    let plan_both = rmerge_solver::compute_depclean_targets(
        &cfg,
        &vdb,
        &[
            "app-misc/jq".parse().unwrap(),
            "dev-libs/oniguruma".parse().unwrap(),
        ],
    );
    assert_eq!(plan_both.removable.len(), 2);
    assert_eq!(plan_both.blocked.len(), 0);
}

#[test]
fn subslot_operator_upgrade_schedules_dependent_rebuild_in_order() {
    let (_tmp, cfg) = empty_config();
    let index = RepoIndex::from_records(
        vec![
            make_record("dev-libs/foo-1.0", "0/1", "", &[], ""),
            make_record("dev-libs/foo-2.0", "0/2", "", &[], ""),
            make_record("app-misc/consumer-1.0", "0", "dev-libs/foo:=", &[], ""),
        ],
        &cfg,
    );

    let mk_inst = |cpv: &str, slot: &str, rdepend: &str| InstalledPkg {
        cpv: cpv.parse().unwrap(),
        eapi: Eapi::Eapi8,
        slot: slot.parse().unwrap(),
        repository: "gentoo".into(),
        use_flags: FxHashSet::default(),
        iuse: Vec::new(),
        rdepend: rdepend.to_owned(),
        pdepend: String::new(),
        bdepend: String::new(),
        idepend: String::new(),
        depend: String::new(),
        description: String::new(),
        counter: 1,
        build_id: None,
        size: 100,
        build_time: 0,
        needed_elf2: Vec::new(),
        provides: String::new(),
        requires: String::new(),
        vdb_dir: PathBuf::new(),
    };

    let vdb = Vdb::from_packages(vec![
        mk_inst("dev-libs/foo-1.0", "0/1", ""),
        mk_inst("app-misc/consumer-1.0", "0", "dev-libs/foo:0/1="),
    ]);

    let opts = SolveOptions {
        update: true,
        ..SolveOptions::default()
    };
    let plan = resolve(
        &["dev-libs/foo".parse().unwrap()],
        &cfg,
        &index,
        &vdb,
        &opts,
    )
    .unwrap();
    let cpvs: Vec<String> = plan.actions.iter().map(|a| a.cpv.to_string()).collect();
    assert_eq!(
        cpvs,
        vec![
            "dev-libs/foo-2.0".to_owned(),
            "app-misc/consumer-1.0".to_owned(),
        ],
        "subslot upgrade must rebuild bound consumer AFTER upgraded lib"
    );
    assert_eq!(plan.actions[1].kind, ActionKind::Reinstall);
}

#[test]
fn profile_package_provided_satisfies_dependency() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let repo = root.join("var/db/repos/gentoo");
    let profile = repo.join("profiles/base");
    fs::create_dir_all(&profile).unwrap();
    fs::write(profile.join("eapi"), "5\n").unwrap();
    fs::write(profile.join("make.defaults"), "ARCH=\"amd64\"\n").unwrap();
    fs::write(profile.join("package.provided"), "virtual/provided-1.0\n").unwrap();
    fs::create_dir_all(root.join("etc/portage/repos.conf")).unwrap();
    fs::write(
        root.join("etc/portage/repos.conf/gentoo.conf"),
        format!(
            "[DEFAULT]\nmain-repo = gentoo\n\n[gentoo]\nlocation = {}\n",
            repo.display()
        ),
    )
    .unwrap();
    std::os::unix::fs::symlink(&profile, root.join("etc/portage/make.profile")).unwrap();
    fs::write(
        root.join("etc/portage/make.conf"),
        "ACCEPT_KEYWORDS=\"amd64\"\n",
    )
    .unwrap();

    let cfg = PortageConfig::load(PortagePaths::new(root, root)).unwrap();
    assert_eq!(cfg.profile.package_provided.len(), 1);

    let index = RepoIndex::from_records(
        vec![make_record(
            "app-misc/needs-prov-1.0",
            "0",
            ">=virtual/provided-1.0",
            &[],
            "",
        )],
        &cfg,
    );
    let plan = resolve(
        &["app-misc/needs-prov".parse().unwrap()],
        &cfg,
        &index,
        &Vdb::default(),
        &SolveOptions::default(),
    )
    .unwrap();
    assert_eq!(plan.actions.len(), 1);
    assert_eq!(plan.actions[0].cpv.to_string(), "app-misc/needs-prov-1.0");
}
