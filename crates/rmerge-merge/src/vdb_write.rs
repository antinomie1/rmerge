use std::fs;
use std::path::Path;

use rmerge_config::{EffectiveUse, PortageConfig};
use rmerge_pms::{Atom, SlotDep};
use rmerge_repo::{ContentEntry, EbuildRecord, Vdb};

use crate::MergeError;
use crate::elf::ElfScanReport;

/// Atomically writes a complete Portage-compatible `/var/db/pkg/<cat>/<pf>/` directory
/// using the `-MERGING-<pf>` staging directory convention.
#[allow(clippy::too_many_arguments)]
pub fn write_vdb_atomic(
    vdb_root: &Path,
    record: &EbuildRecord,
    ebuild_source: Option<&Path>,
    eff_use: &EffectiveUse,
    config: &PortageConfig,
    vdb: &Vdb,
    contents: &[ContentEntry],
    elf: &ElfScanReport,
    env_bz2: &[u8],
    counter: u64,
    total_bytes: u64,
    build_time: u64,
) -> Result<(), MergeError> {
    let cat_dir = vdb_root.join(record.cpv.category.as_str());
    fs::create_dir_all(&cat_dir).map_err(|source| MergeError::Io {
        path: cat_dir.clone(),
        source,
    })?;

    let pf = record.cpv.pf();
    let staging = cat_dir.join(format!("-MERGING-{pf}"));
    let final_dir = cat_dir.join(&pf);

    if staging.exists() {
        let _ = fs::remove_dir_all(&staging);
    }
    fs::create_dir_all(&staging).map_err(|source| MergeError::Io {
        path: staging.clone(),
        source,
    })?;

    let write_line = |name: &str, val: &str| -> Result<(), MergeError> {
        let path = staging.join(name);
        let mut data = val.to_owned();
        if !data.ends_with('\n') {
            data.push('\n');
        }
        fs::write(&path, data).map_err(|source| MergeError::Io { path, source })
    };

    write_line("EAPI", &record.meta.eapi.to_string())?;
    write_line("CATEGORY", record.cpv.category.as_str())?;
    write_line("PF", &pf)?;
    write_line("SLOT", &record.meta.slot.to_string())?;
    write_line("repository", record.repo.as_str())?;
    write_line("DESCRIPTION", &record.meta.description)?;
    write_line("HOMEPAGE", &record.meta.homepage)?;
    write_line("LICENSE", &record.meta.license)?;
    write_line("COUNTER", &counter.to_string())?;
    write_line("SIZE", &total_bytes.to_string())?;
    write_line("BUILD_TIME", &build_time.to_string())?;

    let mut use_sorted: Vec<&str> = eff_use
        .enabled
        .iter()
        .map(compact_str::CompactString::as_str)
        .collect();
    use_sorted.sort_unstable();
    write_line("USE", &use_sorted.join(" "))?;

    let iuse_str = record
        .meta
        .iuse
        .iter()
        .map(compact_str::CompactString::as_str)
        .collect::<Vec<_>>()
        .join(" ");
    write_line("IUSE", &iuse_str)?;

    let kw_str = record
        .meta
        .keywords
        .iter()
        .map(compact_str::CompactString::as_str)
        .collect::<Vec<_>>()
        .join(" ");
    write_line("KEYWORDS", &kw_str)?;

    let phases_str = record
        .meta
        .defined_phases
        .iter()
        .map(compact_str::CompactString::as_str)
        .collect::<Vec<_>>()
        .join(" ");
    if !phases_str.is_empty() {
        write_line("DEFINED_PHASES", &phases_str)?;
    }

    for (name, val, bind_subslots) in [
        ("DEPEND", &record.meta.depend, true),
        ("RDEPEND", &record.meta.rdepend, true),
        ("BDEPEND", &record.meta.bdepend, false),
        ("IDEPEND", &record.meta.idepend, true),
        ("PDEPEND", &record.meta.pdepend, false),
    ] {
        if !val.is_empty() {
            if bind_subslots && val.contains('=') {
                let bound = bind_subslot_operators(val, vdb);
                write_line(name, &bound)?;
            } else {
                write_line(name, val)?;
            }
        }
    }

    for var in [
        "CFLAGS", "CXXFLAGS", "LDFLAGS", "CHOST", "CBUILD", "FEATURES",
    ] {
        if let Some(v) = config.var(var) {
            write_line(var, v)?;
        }
    }

    // Write `CONTENTS`
    let mut contents_buf = String::with_capacity(contents.len() * 64);
    for c in contents {
        contents_buf.push_str(&c.to_string());
        contents_buf.push('\n');
    }
    let contents_path = staging.join("CONTENTS");
    fs::write(&contents_path, contents_buf).map_err(|source| MergeError::Io {
        path: contents_path,
        source,
    })?;

    // Write ELF linkage metadata
    if !elf.needed_lines.is_empty() {
        write_line("NEEDED", &elf.needed_lines.join("\n"))?;
    }
    if !elf.needed_elf2_lines.is_empty() {
        write_line("NEEDED.ELF.2", &elf.needed_elf2_lines.join("\n"))?;
    }
    if !elf.provides.is_empty() {
        write_line("PROVIDES", &elf.provides)?;
    }
    if !elf.requires.is_empty() {
        write_line("REQUIRES", &elf.requires)?;
    }

    // Write `environment.bz2`
    if !env_bz2.is_empty() {
        let env_path = staging.join("environment.bz2");
        fs::write(&env_path, env_bz2).map_err(|source| MergeError::Io {
            path: env_path,
            source,
        })?;
    }

    // Copy original `<pf>.ebuild`
    if let Some(eb) = ebuild_source
        && eb.is_file()
    {
        let dst = staging.join(format!("{pf}.ebuild"));
        let _ = fs::copy(eb, dst);
    }

    // Atomic swap into final VDB location
    if final_dir.exists() {
        let backup = cat_dir.join(format!("-OLD-{pf}"));
        let _ = fs::remove_dir_all(&backup);
        fs::rename(&final_dir, &backup).map_err(|source| MergeError::Io {
            path: final_dir.clone(),
            source,
        })?;
        fs::rename(&staging, &final_dir).map_err(|source| MergeError::Io {
            path: final_dir.clone(),
            source,
        })?;
        let _ = fs::remove_dir_all(&backup);
    } else {
        fs::rename(&staging, &final_dir).map_err(|source| MergeError::Io {
            path: final_dir,
            source,
        })?;
    }

    Ok(())
}

/// Rewrites PMS EAPI 5+ `:=` and `:slot=` subslot operators in a dependency string into
/// concrete `:slot/subslot=` bindings against the currently installed packages in `vdb`.
fn bind_subslot_operators(raw: &str, vdb: &Vdb) -> String {
    let mut out = String::with_capacity(raw.len() + 16);
    for (idx, tok) in raw.split_whitespace().enumerate() {
        if idx > 0 {
            out.push(' ');
        }
        if tok.contains(':')
            && tok.contains('=')
            && !matches!(tok, "(" | ")" | "||" | "^^" | "??")
            && !tok.ends_with('?')
            && let Ok(mut atom) = tok.parse::<Atom>()
            && !atom.is_blocker()
            && atom.slot.as_ref().is_some_and(SlotDep::triggers_rebuild)
            && let Some(inst) = vdb.find_matching(&atom).into_iter().next()
        {
            atom.slot = Some(SlotDep::Exact {
                slot: inst.slot.slot.clone(),
                subslot: Some(compact_str::CompactString::new(
                    inst.slot.effective_subslot(),
                )),
                rebuild: true,
            });
            out.push_str(&atom.to_string());
            continue;
        }
        out.push_str(tok);
    }
    out
}
