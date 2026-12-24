use std::fs;
use std::path::Path;
use std::process::Command;

use tempfile::tempdir;

fn rmerge_bin() -> &'static str {
    env!("CARGO_BIN_EXE_rmerge")
}

fn write_file(path: &Path, content: &str) {
    if let Some(p) = path.parent() {
        fs::create_dir_all(p).unwrap();
    }
    fs::write(path, content).unwrap();
}

#[test]
fn helper_ver_test_pms_semantics() {
    let ok = Command::new(rmerge_bin())
        .args(["__helper", "ver-test", "1.02", "-lt", "1.1"])
        .status()
        .unwrap();
    assert!(ok.success());

    let eq = Command::new(rmerge_bin())
        .args(["__helper", "ver-test", "1.0-r0", "-eq", "1.0"])
        .status()
        .unwrap();
    assert!(eq.success());

    let fail = Command::new(rmerge_bin())
        .args(["__helper", "ver-test", "2.0", "-lt", "1.0"])
        .status()
        .unwrap();
    assert!(!fail.success());
}

#[test]
fn cli_full_install_gpkg_and_unmerge_with_sandbox_and_i18n() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let repo = root.join("var/db/repos/demo");

    write_file(
        &root.join("etc/portage/repos.conf/demo.conf"),
        &format!(
            "[DEFAULT]\nmain-repo = demo\n\n[demo]\nlocation = {}\n",
            repo.display()
        ),
    );
    write_file(
        &root.join("etc/portage/make.conf"),
        &format!(
            "ACCEPT_KEYWORDS=\"amd64\"\nUSE=\"\"\nPORTAGE_TMPDIR=\"{}\"\nDISTDIR=\"{}\"\nPKGDIR=\"{}\"\n",
            root.join("var/tmp").display(),
            root.join("var/cache/distfiles").display(),
            root.join("var/cache/binpkgs").display(),
        ),
    );
    write_file(
        &repo.join("metadata/md5-cache/app-misc/demo-1.0"),
        "EAPI=8\nSLOT=0\nDESCRIPTION=Demo CLI package\nKEYWORDS=amd64\nIUSE=+greet\n",
    );
    write_file(
        &repo.join("app-misc/demo/demo-1.0.ebuild"),
        r#"EAPI=8
DESCRIPTION="Demo CLI package"
SLOT="0"
KEYWORDS="amd64"
IUSE="+greet"

src_unpack() {
    mkdir -p "${S}"
}

src_compile() {
    ver_test 1.0 -lt 2.0 || die "ver_test failed"
    printf '#!/bin/sh\necho ok\n' > "${S}/demo-bin"
}

src_install() {
    dobin "${S}/demo-bin"
}
"#,
    );

    // 1. Pretend in Simplified Chinese
    let pretend_zh = Command::new(rmerge_bin())
        .args([
            "--lang",
            "zh",
            "--root",
            &root.to_string_lossy(),
            "--config-root",
            &root.to_string_lossy(),
            "-pv",
            "app-misc/demo",
        ])
        .output()
        .unwrap();
    assert!(
        pretend_zh.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&pretend_zh.stderr)
    );
    let zh_out = String::from_utf8_lossy(&pretend_zh.stdout);
    assert!(zh_out.contains("安装与更新计划"));
    assert!(zh_out.contains("app-misc/demo-1.0"));

    // 2. Full build + Landlock sandbox + GPKG + atomic merge + world update in English
    let install = Command::new(rmerge_bin())
        .args([
            "--lang",
            "en",
            "--root",
            &root.to_string_lossy(),
            "--config-root",
            &root.to_string_lossy(),
            "-b",
            "-q",
            "app-misc/demo",
        ])
        .output()
        .unwrap();
    assert!(
        install.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&install.stderr)
    );
    assert!(root.join("usr/bin/demo-bin").is_file());
    assert!(root.join("var/db/pkg/app-misc/demo-1.0/CONTENTS").is_file());
    assert!(
        root.join("var/cache/binpkgs/app-misc/demo/demo-1.0.gpkg.tar")
            .is_file()
    );
    assert_eq!(
        fs::read_to_string(root.join("var/lib/portage/world")).unwrap(),
        "app-misc/demo\n"
    );

    // 3. Unmerge via `-C`
    let unmerge = Command::new(rmerge_bin())
        .args([
            "--lang",
            "en",
            "--root",
            &root.to_string_lossy(),
            "--config-root",
            &root.to_string_lossy(),
            "-C",
            "app-misc/demo",
        ])
        .output()
        .unwrap();
    assert!(unmerge.status.success());
    assert!(!root.join("usr/bin/demo-bin").exists());
    assert!(!root.join("var/db/pkg/app-misc/demo-1.0").exists());
    assert_eq!(
        fs::read_to_string(root.join("var/lib/portage/world")).unwrap(),
        ""
    );
}

#[test]
fn cli_parallel_dag_build_j4_and_sync_exit_cleanly() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let repo = root.join("var/db/repos/dag");

    write_file(
        &root.join("etc/portage/repos.conf/dag.conf"),
        &format!(
            "[DEFAULT]\nmain-repo = dag\n\n[dag]\nlocation = {}\n",
            repo.display()
        ),
    );
    write_file(
        &root.join("etc/portage/make.conf"),
        &format!(
            "ACCEPT_KEYWORDS=\"amd64\"\nUSE=\"\"\nPORTAGE_TMPDIR=\"{}\"\nDISTDIR=\"{}\"\nPKGDIR=\"{}\"\n",
            root.join("var/tmp").display(),
            root.join("var/cache/distfiles").display(),
            root.join("var/cache/binpkgs").display(),
        ),
    );

    // Build a diamond DAG: base -> (left, right) -> top
    let pkgs = [
        ("dev-libs/base-1.0", "", "base"),
        ("dev-libs/left-1.0", "dev-libs/base", "left"),
        ("dev-libs/right-1.0", "dev-libs/base", "right"),
        ("app-misc/top-1.0", "dev-libs/left dev-libs/right", "top"),
    ];

    for (cpv, rdep, short) in pkgs {
        let (cat, pf) = cpv.split_once('/').unwrap();
        let pkg = pf.split_once('-').unwrap().0;
        write_file(
            &repo.join(format!("metadata/md5-cache/{cat}/{pf}")),
            &format!(
                "EAPI=8\nSLOT=0\nDESCRIPTION={short}\nKEYWORDS=amd64\nRDEPEND={rdep}\nDEPEND={rdep}\n"
            ),
        );
        let check_line = if short == "top" {
            "has_version dev-libs/left || die \"missing left\"\nhas_version dev-libs/right || die \"missing right\"\n"
        } else {
            ""
        };
        write_file(
            &repo.join(format!("{cat}/{pkg}/{pf}.ebuild")),
            &format!(
                r#"EAPI=8
DESCRIPTION="{short}"
SLOT="0"
KEYWORDS="amd64"
src_unpack() {{ mkdir -p "${{S}}"; }}
src_compile() {{
    {check_line}
    printf '#!/bin/sh\necho {short}\n' > "${{S}}/{short}-bin"
}}
src_install() {{ dobin "${{S}}/{short}-bin"; }}
"#
            ),
        );
    }

    let out = Command::new(rmerge_bin())
        .args([
            "--lang",
            "en",
            "--root",
            &root.to_string_lossy(),
            "--config-root",
            &root.to_string_lossy(),
            "-j",
            "4",
            "-q",
            "app-misc/top",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "parallel -j4 failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    for short in ["base", "left", "right", "top"] {
        assert!(root.join(format!("usr/bin/{short}-bin")).is_file());
    }
    assert!(root.join("var/db/pkg/app-misc/top-1.0/CONTENTS").is_file());
}
