use std::fs;
use std::path::Path;

use rmerge_config::{PortageConfig, PortagePaths};
use rmerge_repo::RepoIndex;
use tempfile::tempdir;

fn write(path: &Path, content: &str) {
    if let Some(p) = path.parent() {
        fs::create_dir_all(p).unwrap();
    }
    fs::write(path, content).unwrap();
}

#[test]
fn uncached_overlay_evaluates_bash_conditionals_and_eclasses() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let overlay = root.join("var/db/repos/custom");

    write(
        &root.join("etc/portage/repos.conf/custom.conf"),
        &format!(
            "[DEFAULT]\nmain-repo = custom\n\n[custom]\nlocation = {}\n",
            overlay.display()
        ),
    );
    write(
        &overlay.join("eclass/extra-iuse.eclass"),
        "IUSE=\"debug\"\n",
    );

    // Live 9999 vs versioned ebuild with conditional KEYWORDS + eclass inherit
    let ebuild_body = r#"EAPI=8
inherit extra-iuse
DESCRIPTION="Conditional keywords demo"
SLOT="0"
IUSE="+cli"
if [[ ${PV} == 9999 ]]; then
    PROPERTIES+=" live"
else
    KEYWORDS="~amd64"
fi
"#;
    write(&overlay.join("app-misc/demo/demo-2.0.ebuild"), ebuild_body);
    write(&overlay.join("app-misc/demo/demo-9999.ebuild"), ebuild_body);

    let cfg = PortageConfig::load(PortagePaths::new(root, root)).unwrap();
    let idx = RepoIndex::rebuild(&cfg).unwrap();
    let versions: Vec<_> = idx.versions_for("app-misc/demo").collect();
    assert_eq!(versions.len(), 2);

    let v9999 = versions
        .iter()
        .find(|r| r.cpv.version.to_string() == "9999")
        .unwrap();
    let v2 = versions
        .iter()
        .find(|r| r.cpv.version.to_string() == "2.0")
        .unwrap();

    // 9999 live ebuild MUST NOT inherit KEYWORDS from the else branch
    assert_eq!(v9999.meta.keywords.len(), 0);
    assert_eq!(v2.meta.keywords, vec!["~amd64"]);

    // Both versions MUST include eclass-injected `debug` alongside ebuild `+cli`
    assert!(v2.meta.iuse.iter().any(|f| f == "debug"));
    assert!(v2.meta.iuse.iter().any(|f| f == "+cli"));
}

#[test]
fn uncached_overlay_evaluates_ver_rs_ver_cut_export_functions_and_defined_phases() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let overlay = root.join("var/db/repos/custom");

    write(
        &root.join("etc/portage/repos.conf/custom.conf"),
        &format!(
            "[DEFAULT]\nmain-repo = custom\n\n[custom]\nlocation = {}\n",
            overlay.display()
        ),
    );
    write(
        &overlay.join("eclass/mini-gnome.eclass"),
        r#"GNOME_REL="$(ver_cut 1-2)"
GNOME_PV="$(ver_rs 1- .)"
SRC_URI="https://example.org/${PN}/${GNOME_REL}/${PN}-${GNOME_PV}.tar.xz"
mini-gnome_pkg_postinst() { :; }
EXPORT_FUNCTIONS pkg_postinst
"#,
    );
    write(
        &overlay.join("x11-libs/sample/sample-0.8.9.ebuild"),
        r#"EAPI=8
inherit mini-gnome
DESCRIPTION="PMS overlay metadata test"
SLOT="0"
KEYWORDS="amd64"
src_configure() { :; }
"#,
    );

    let cfg = PortageConfig::load(PortagePaths::new(root, root)).unwrap();
    let idx = RepoIndex::rebuild(&cfg).unwrap();
    let rec = idx.versions_for("x11-libs/sample").next().unwrap();

    assert_eq!(
        rec.meta.src_uri,
        "https://example.org/sample/0.8/sample-0.8.9.tar.xz"
    );
    assert!(rec.meta.defined_phases.iter().any(|p| p == "configure"));
    assert!(rec.meta.defined_phases.iter().any(|p| p == "postinst"));
    assert!(rec.meta.inherit.iter().any(|e| e == "mini-gnome"));
}
