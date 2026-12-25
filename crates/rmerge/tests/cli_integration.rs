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
        root.join("var/cache/binpkgs/app-misc/demo/demo-1.0-1.gpkg.tar")
            .is_file()
    );
    assert!(root.join("var/cache/binpkgs/Packages").is_file());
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

    // 4. Reinstall purely from local `${PKGDIR}` via `-K` (`--usepkgonly`) with zero source build
    let bin_reinstall = Command::new(rmerge_bin())
        .args([
            "--lang",
            "en",
            "--root",
            &root.to_string_lossy(),
            "--config-root",
            &root.to_string_lossy(),
            "-K",
            "-1",
            "-q",
            "app-misc/demo",
        ])
        .output()
        .unwrap();
    assert!(
        bin_reinstall.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&bin_reinstall.stderr)
    );
    assert!(root.join("usr/bin/demo-bin").is_file());
    let bin_stdout = String::from_utf8_lossy(&bin_reinstall.stdout);
    assert!(bin_stdout.contains("[local]"), "stdout: {bin_stdout}");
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

#[test]
fn cli_remote_binhost_sync_304_getbinpkgonly_and_location_cache() {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let dir = tempdir().unwrap();
    let root = dir.path();
    let repo = root.join("var/db/repos/testrepo");
    let binhost_loc = root.join("var/cache/binhost/mybin");

    // 1. Build a valid GPKG binary package payload served by a local HTTP binhost.
    let img_dir = dir.path().join("pkg_img");
    write_file(
        &img_dir.join("usr/bin/binhello"),
        "#!/bin/sh\necho from-binhost\n",
    );
    let gpkg_src = dir.path().join("binhello-1.0-2.gpkg.tar");
    let mut gpkg = rmerge_repo::GpkgBuilder::new("binhello-1.0", Some(2));
    gpkg.add_metadata("PF", b"binhello-1.0".to_vec());
    gpkg.add_metadata("SLOT", b"0".to_vec());
    gpkg.add_metadata("EAPI", b"8".to_vec());
    gpkg.add_metadata("USE", b"fast".to_vec());
    gpkg.build(&img_dir, &gpkg_src).unwrap();

    let gpkg_bytes = Arc::new(fs::read(&gpkg_src).unwrap());
    let digests = rmerge_repo::compute_file_digests(&gpkg_src).unwrap();
    let packages_idx = Arc::new(format!(
        "PACKAGES: 1\nTIMESTAMP: 1700000000\nVERSION: 0\n\n\
         BUILD_ID: 2\nBUILD_TIME: 1700000000\nCPV: app-misc/binhello-1.0\n\
         EAPI: 8\nIUSE: +fast\nMD5: {}\nPATH: app-misc/binhello/binhello-1.0-2.gpkg.tar\n\
         SHA512: {}\nBLAKE2B: {}\nSIZE: {}\nSLOT: 0\nUSE: fast\n\n",
        digests.md5, digests.sha512, digests.blake2b, digests.size
    ));

    // 2. Start lightweight local HTTP server supporting `If-Modified-Since` -> 304.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_srv = Arc::clone(&stop);
    let pkg_srv = Arc::clone(&packages_idx);
    let archive_srv = Arc::clone(&gpkg_bytes);

    let srv = std::thread::spawn(move || {
        listener.set_nonblocking(true).unwrap();
        while !stop_srv.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let pkg = Arc::clone(&pkg_srv);
                    let bin = Arc::clone(&archive_srv);
                    std::thread::spawn(move || {
                        let mut reader = BufReader::new(stream.try_clone().unwrap());
                        let mut req_line = String::new();
                        if reader.read_line(&mut req_line).is_err() {
                            return;
                        }
                        let mut has_ims = false;
                        loop {
                            let mut hdr = String::new();
                            if reader.read_line(&mut hdr).unwrap_or(0) == 0 || hdr == "\r\n" {
                                break;
                            }
                            if hdr.to_ascii_lowercase().starts_with("if-modified-since:") {
                                has_ims = true;
                            }
                        }
                        let is_head = req_line.starts_with("HEAD ");
                        let path = req_line.split_whitespace().nth(1).unwrap_or("/");
                        if path == "/Packages" {
                            if has_ims {
                                let _ = stream.write_all(
                                    b"HTTP/1.1 304 Not Modified\r\nConnection: close\r\n\r\n",
                                );
                            } else {
                                let hdr = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                    pkg.len()
                                );
                                let _ = stream.write_all(hdr.as_bytes());
                                if !is_head {
                                    let _ = stream.write_all(pkg.as_bytes());
                                }
                            }
                        } else if path == "/app-misc/binhello/binhello-1.0-2.gpkg.tar" {
                            let hdr = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                bin.len()
                            );
                            let _ = stream.write_all(hdr.as_bytes());
                            if !is_head {
                                let _ = stream.write_all(&bin);
                            }
                        } else {
                            let _ = stream.write_all(
                                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                            );
                        }
                    });
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });

    // 3. Configure repo + binrepos.conf pointing to local HTTP binhost.
    write_file(
        &root.join("etc/portage/repos.conf/testrepo.conf"),
        &format!(
            "[DEFAULT]\nmain-repo = testrepo\n\n[testrepo]\nlocation = {}\n",
            repo.display()
        ),
    );
    write_file(
        &root.join("etc/portage/binrepos.conf/mybin.conf"),
        &format!(
            "[mybin]\npriority = 100\nsync-uri = http://{addr}\nlocation = {}\n",
            binhost_loc.display()
        ),
    );
    write_file(
        &root.join("etc/portage/make.conf"),
        &format!(
            "ACCEPT_KEYWORDS=\"amd64\"\nPORTAGE_TMPDIR=\"{}\"\nDISTDIR=\"{}\"\nPKGDIR=\"{}\"\n",
            root.join("var/tmp").display(),
            root.join("var/cache/distfiles").display(),
            root.join("var/cache/binpkgs").display(),
        ),
    );
    write_file(
        &repo.join("metadata/md5-cache/app-misc/binhello-1.0"),
        "EAPI=8\nSLOT=0\nKEYWORDS=amd64\nIUSE=+fast\nDESCRIPTION=Binpkg test\n",
    );
    write_file(
        &repo.join("app-misc/binhello/binhello-1.0.ebuild"),
        "EAPI=8\nSLOT=0\nKEYWORDS=amd64\nIUSE=+fast\nsrc_compile() { die \"must not compile\"; }\n",
    );
    write_file(
        &repo.join("metadata/md5-cache/app-misc/nobin-1.0"),
        "EAPI=8\nSLOT=0\nKEYWORDS=amd64\nDESCRIPTION=No binpkg test\n",
    );
    write_file(
        &repo.join("app-misc/nobin/nobin-1.0.ebuild"),
        "EAPI=8\nSLOT=0\nKEYWORDS=amd64\n",
    );

    // 4. First `--sync-binhosts` downloads Packages; second gets 304 Not Modified!
    let sync1 = Command::new(rmerge_bin())
        .args([
            "--lang",
            "en",
            "--root",
            &root.to_string_lossy(),
            "--config-root",
            &root.to_string_lossy(),
            "--sync-binhosts",
        ])
        .output()
        .unwrap();
    assert!(sync1.status.success());
    assert!(String::from_utf8_lossy(&sync1.stdout).contains("updated"));

    let sync2 = Command::new(rmerge_bin())
        .args([
            "--lang",
            "en",
            "--root",
            &root.to_string_lossy(),
            "--config-root",
            &root.to_string_lossy(),
            "--sync-binhosts",
        ])
        .output()
        .unwrap();
    assert!(sync2.status.success());
    assert!(String::from_utf8_lossy(&sync2.stdout).contains("up to date"));

    // 5. `-G` (`--getbinpkgonly`) installs purely from binhost into `binrepo.location` + `${ROOT}`!
    let inst = Command::new(rmerge_bin())
        .args([
            "--lang",
            "en",
            "--root",
            &root.to_string_lossy(),
            "--config-root",
            &root.to_string_lossy(),
            "-G",
            "-1",
            "-q",
            "app-misc/binhello",
        ])
        .output()
        .unwrap();
    assert!(
        inst.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&inst.stderr)
    );
    assert!(root.join("usr/bin/binhello").is_file());
    assert!(
        binhost_loc
            .join("app-misc/binhello/binhello-1.0-2.gpkg.tar")
            .is_file()
    );
    assert!(String::from_utf8_lossy(&inst.stdout).contains("[mybin]"));

    // 6. `-G` fails cleanly when no binary package exists (never falls back to compiling).
    let missing = Command::new(rmerge_bin())
        .args([
            "--lang",
            "en",
            "--root",
            &root.to_string_lossy(),
            "--config-root",
            &root.to_string_lossy(),
            "-G",
            "-1",
            "app-misc/nobin",
        ])
        .output()
        .unwrap();
    assert!(!missing.status.success());

    stop.store(true, Ordering::Relaxed);
    let _ = srv.join();
}

#[test]
fn cli_live_build_streaming_vs_quiet_build_and_parallel_modes() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let repo = root.join("var/db/repos/streamrepo");

    write_file(
        &root.join("etc/portage/repos.conf/streamrepo.conf"),
        &format!(
            "[DEFAULT]\nmain-repo = streamrepo\n\n[streamrepo]\nlocation = {}\n",
            repo.display()
        ),
    );
    write_file(
        &root.join("etc/portage/make.conf"),
        &format!(
            "ACCEPT_KEYWORDS=\"amd64\"\nFEATURES=\"keepwork\"\nPORTAGE_TMPDIR=\"{}\"\nDISTDIR=\"{}\"\nPKGDIR=\"{}\"\n",
            root.join("var/tmp").display(),
            root.join("var/cache/distfiles").display(),
            root.join("var/cache/binpkgs").display(),
        ),
    );
    write_file(
        &repo.join("metadata/md5-cache/app-misc/streamdemo-1.0"),
        "EAPI=8\nSLOT=0\nDESCRIPTION=Build output streaming test\nKEYWORDS=amd64\n",
    );
    write_file(
        &repo.join("app-misc/streamdemo/streamdemo-1.0.ebuild"),
        r#"EAPI=8
DESCRIPTION="Build output streaming test"
SLOT="0"
KEYWORDS="amd64"

src_unpack() {
    mkdir -p "${S}"
}

src_compile() {
    echo "COMPILE_STDOUT_MARKER_42"
    echo "COMPILE_STDERR_MARKER_99" >&2
    printf '#!/bin/sh\necho hi\n' > "${S}/streamdemo"
}

src_install() {
    dobin "${S}/streamdemo"
}
"#,
    );

    let build_log = root.join("var/tmp/portage/app-misc/streamdemo-1.0/temp/build.log");
    let root_str = root.to_string_lossy().into_owned();

    // 1. Default sequential non-quiet build: streams compiler stdout+stderr + phase banner + [ok]
    let seq = Command::new(rmerge_bin())
        .args([
            "--lang",
            "zh",
            "--root",
            &root_str,
            "--config-root",
            &root_str,
            "-1",
            "app-misc/streamdemo",
        ])
        .output()
        .unwrap();
    assert!(
        seq.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&seq.stderr)
    );
    let seq_err = String::from_utf8_lossy(&seq.stderr);
    assert!(
        seq_err.contains(">>> app-misc/streamdemo-1.0 :: src_compile"),
        "missing phase banner in stderr:\n{seq_err}"
    );
    assert!(
        seq_err.contains("COMPILE_STDOUT_MARKER_42"),
        "missing stdout compiler line in stderr:\n{seq_err}"
    );
    assert!(
        seq_err.contains("COMPILE_STDERR_MARKER_99"),
        "missing stderr compiler line in stderr:\n{seq_err}"
    );
    assert!(
        seq_err.contains("[ok] [src] app-misc/streamdemo-1.0"),
        "missing unified [ok] line in stderr:\n{seq_err}"
    );
    let log_text = fs::read_to_string(&build_log).unwrap();
    assert!(log_text.contains("COMPILE_STDOUT_MARKER_42"));
    assert!(log_text.contains("COMPILE_STDERR_MARKER_99"));

    // 2. `--quiet-build=y`: suppresses compiler output & phase banners, keeps [ok] & build.log
    let _ = fs::remove_file(&build_log);
    let qb = Command::new(rmerge_bin())
        .args([
            "--lang",
            "en",
            "--root",
            &root_str,
            "--config-root",
            &root_str,
            "-1",
            "--quiet-build=y",
            "app-misc/streamdemo",
        ])
        .output()
        .unwrap();
    assert!(qb.status.success());
    let qb_err = String::from_utf8_lossy(&qb.stderr);
    assert!(
        !qb_err.contains("COMPILE_STDOUT_MARKER_42"),
        "compiler output leaked under --quiet-build=y:\n{qb_err}"
    );
    assert!(
        !qb_err.contains(">>> app-misc/streamdemo-1.0"),
        "phase banner leaked under --quiet-build=y:\n{qb_err}"
    );
    assert!(
        qb_err.contains("[ok] [src] app-misc/streamdemo-1.0"),
        "expected [ok] summary under --quiet-build=y:\n{qb_err}"
    );
    assert!(
        fs::read_to_string(&build_log)
            .unwrap()
            .contains("COMPILE_STDOUT_MARKER_42")
    );

    // 3. Parallel `-j2`: suppresses compiler output & phase banners, keeps [ok] & build.log
    let _ = fs::remove_file(&build_log);
    let par = Command::new(rmerge_bin())
        .args([
            "--lang",
            "en",
            "--root",
            &root_str,
            "--config-root",
            &root_str,
            "-1",
            "-j2",
            "app-misc/streamdemo",
        ])
        .output()
        .unwrap();
    assert!(par.status.success());
    let par_err = String::from_utf8_lossy(&par.stderr);
    assert!(
        !par_err.contains("COMPILE_STDOUT_MARKER_42"),
        "compiler output leaked under -j2:\n{par_err}"
    );
    assert!(
        par_err.contains("[ok] [src] app-misc/streamdemo-1.0"),
        "expected [ok] summary under -j2:\n{par_err}"
    );
    assert!(
        fs::read_to_string(&build_log)
            .unwrap()
            .contains("COMPILE_STDOUT_MARKER_42")
    );

    // 4. Full quiet `-q`: suppresses all build/status stderr output while still recording build.log
    let _ = fs::remove_file(&build_log);
    let quiet = Command::new(rmerge_bin())
        .args([
            "--lang",
            "en",
            "--root",
            &root_str,
            "--config-root",
            &root_str,
            "-1",
            "-q",
            "app-misc/streamdemo",
        ])
        .output()
        .unwrap();
    assert!(quiet.status.success());
    let quiet_stderr = String::from_utf8_lossy(&quiet.stderr);
    assert!(
        quiet_stderr.trim().is_empty(),
        "expected silent stderr under -q, got:\n{quiet_stderr}"
    );
    assert!(
        fs::read_to_string(&build_log)
            .unwrap()
            .contains("COMPILE_STDOUT_MARKER_42")
    );
}

#[test]
fn cli_pms_lifecycle_hooks_pretend_preinst_postinst_prerm_postrm() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let repo = root.join("var/db/repos/hookrepo");
    let trace_file = root.join("hook_trace.log");

    write_file(
        &root.join("etc/portage/repos.conf/hookrepo.conf"),
        &format!(
            "[DEFAULT]\nmain-repo = hookrepo\n\n[hookrepo]\nlocation = {}\n",
            repo.display()
        ),
    );
    write_file(
        &root.join("etc/portage/make.conf"),
        &format!(
            "ACCEPT_KEYWORDS=\"amd64\"\nFEATURES=\"-sandbox\"\nPORTAGE_TMPDIR=\"{}\"\nDISTDIR=\"{}\"\nPKGDIR=\"{}\"\n",
            root.join("var/tmp").display(),
            root.join("var/cache/distfiles").display(),
            root.join("var/cache/binpkgs").display(),
        ),
    );

    let make_ebuild = |ver: &str| {
        format!(
            r#"EAPI=9
SLOT="0"
KEYWORDS="amd64"

pkg_pretend() {{
    printf 'pretend:{ver}:%s\n' "${{MERGE_TYPE}}" >> "{trace}"
}}
src_unpack() {{ mkdir -p "${{S}}"; }}
src_install() {{
    insinto /etc
    newins - hookver <<<"{ver}"
}}
pkg_preinst() {{
    printf 'preinst:{ver}:%s:%s\n' "${{MERGE_TYPE}}" "${{REPLACING_VERSIONS}}" >> "{trace}"
}}
pkg_postinst() {{
    local vr="no"
    ver_replacing -lt 2.0 && vr="lt2"
    printf 'postinst:{ver}:%s:%s:%s\n' "${{MERGE_TYPE}}" "${{REPLACING_VERSIONS}}" "${{vr}}" >> "{trace}"
}}
pkg_prerm() {{
    printf 'prerm:{ver}:%s\n' "${{REPLACED_BY_VERSION}}" >> "{trace}"
}}
pkg_postrm() {{
    printf 'postrm:{ver}:%s\n' "${{REPLACED_BY_VERSION}}" >> "{trace}"
}}
"#,
            trace = trace_file.display()
        )
    };

    for ver in ["1.0", "2.0"] {
        write_file(
            &repo.join(format!("metadata/md5-cache/app-misc/hookpkg-{ver}")),
            "EAPI=9\nSLOT=0\nKEYWORDS=amd64\nDEFINED_PHASES=install postinst postrm preinst prerm pretend unpack\n",
        );
        write_file(
            &repo.join(format!("app-misc/hookpkg/hookpkg-{ver}.ebuild")),
            &make_ebuild(ver),
        );
    }

    let root_str = root.to_string_lossy().into_owned();

    // 1. Install 1.0
    let inst1 = Command::new(rmerge_bin())
        .args([
            "--root",
            &root_str,
            "--config-root",
            &root_str,
            "-q",
            "=app-misc/hookpkg-1.0",
        ])
        .output()
        .unwrap();
    assert!(
        inst1.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&inst1.stderr)
    );

    // 2. Upgrade 1.0 -> 2.0
    let inst2 = Command::new(rmerge_bin())
        .args([
            "--root",
            &root_str,
            "--config-root",
            &root_str,
            "-q",
            "=app-misc/hookpkg-2.0",
        ])
        .output()
        .unwrap();
    assert!(
        inst2.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&inst2.stderr)
    );

    // 3. Unmerge 2.0
    let unm = Command::new(rmerge_bin())
        .args([
            "--root",
            &root_str,
            "--config-root",
            &root_str,
            "-q",
            "-C",
            "app-misc/hookpkg",
        ])
        .output()
        .unwrap();
    assert!(
        unm.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&unm.stderr)
    );

    let trace = fs::read_to_string(&trace_file).unwrap();
    let lines: Vec<&str> = trace.lines().collect();
    assert_eq!(
        lines,
        vec![
            "pretend:1.0:source",
            "preinst:1.0:source:",
            "postinst:1.0:source::no",
            "pretend:2.0:source",
            "preinst:2.0:source:1.0",
            "prerm:1.0:2.0",
            "postrm:1.0:2.0",
            "postinst:2.0:source:1.0:lt2",
            "prerm:2.0:",
            "postrm:2.0:",
        ],
        "unexpected lifecycle hook trace:\n{trace}"
    );
}
