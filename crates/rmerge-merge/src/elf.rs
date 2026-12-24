use std::fs;
use std::path::{Path, PathBuf};

use goblin::elf::{Elf, header};
use rayon::prelude::*;

/// Aggregated ELF metadata formatted identically to Portage VDB (`NEEDED.ELF.2`, `PROVIDES`, `REQUIRES`).
#[derive(Debug, Clone, Default)]
pub struct ElfScanReport {
    pub needed_lines: Vec<String>,
    pub needed_elf2_lines: Vec<String>,
    pub provides: String,
    pub requires: String,
}

/// Scans all staged regular files in parallel with `goblin` to extract `SONAME`/`DT_NEEDED`/`RPATH`.
pub fn scan_image_elfs(image_root: &Path, rel_files: &[PathBuf]) -> ElfScanReport {
    let records: Vec<ElfRecord> = rel_files
        .par_iter()
        .filter_map(|rel| inspect_elf(image_root, rel))
        .collect();

    if records.is_empty() {
        return ElfScanReport::default();
    }

    let mut needed_lines = Vec::new();
    let mut needed_elf2_lines = Vec::new();
    let mut provides_by_arch: Vec<(String, String)> = Vec::new();
    let mut requires_by_arch: Vec<(String, String)> = Vec::new();

    for rec in records {
        if !rec.needed.is_empty() {
            needed_lines.push(format!("{} {}", rec.abs_path, rec.needed.join(",")));
        }
        // Portage NEEDED.ELF.2 format: `<arch>;<path>;<soname>;<rpath>;<needed>;<multilib>`
        needed_elf2_lines.push(format!(
            "{};{};{};{};{};{}",
            rec.arch_tag,
            rec.abs_path,
            rec.soname.as_deref().unwrap_or(""),
            rec.runpath.join(":"),
            rec.needed.join(","),
            rec.multilib_cat
        ));

        if let Some(soname) = rec.soname {
            provides_by_arch.push((rec.multilib_cat.clone(), soname));
        }
        for dep in rec.needed {
            requires_by_arch.push((rec.multilib_cat.clone(), dep));
        }
    }

    ElfScanReport {
        needed_lines,
        needed_elf2_lines,
        provides: format_arch_list(&mut provides_by_arch),
        requires: format_arch_list(&mut requires_by_arch),
    }
}

struct ElfRecord {
    arch_tag: &'static str,
    multilib_cat: String,
    abs_path: String,
    soname: Option<String>,
    needed: Vec<String>,
    runpath: Vec<String>,
}

fn inspect_elf(image_root: &Path, rel: &Path) -> Option<ElfRecord> {
    let full = image_root.join(rel);
    let bytes = fs::read(&full).ok()?;
    if bytes.len() < 4 || &bytes[..4] != b"\x7fELF" {
        return None;
    }
    let elf = Elf::parse(&bytes).ok()?;
    let (arch_tag, multilib_cat) = match (elf.header.e_machine, elf.is_64) {
        (header::EM_X86_64, true) => ("ELF_X86_64", "x86_64"),
        (header::EM_386, false) => ("ELF_I386", "x86_32"),
        (header::EM_AARCH64, true) => ("ELF_AARCH64", "arm_64"),
        (header::EM_RISCV, true) => ("ELF_RISCV64", "riscv_64"),
        _ if elf.is_64 => ("ELF_64", "64"),
        _ => ("ELF_32", "32"),
    };

    let soname = elf.soname.map(ToOwned::to_owned);
    let needed: Vec<String> = elf.libraries.iter().map(|&s| s.to_owned()).collect();
    let runpath: Vec<String> = elf
        .runpaths
        .iter()
        .chain(elf.rpaths.iter())
        .map(|&s| s.to_owned())
        .collect();

    Some(ElfRecord {
        arch_tag,
        multilib_cat: multilib_cat.to_owned(),
        abs_path: format!("/{}", rel.display()),
        soname,
        needed,
        runpath,
    })
}

fn format_arch_list(pairs: &mut [(String, String)]) -> String {
    pairs.sort();
    let mut out = String::new();
    let mut last_arch = String::new();
    let mut last_item = String::new();
    for (arch, item) in pairs.iter() {
        if *arch != last_arch {
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(arch);
            out.push(':');
            last_arch.clone_from(arch);
            last_item.clear();
        }
        if *item != last_item {
            out.push(' ');
            out.push_str(item);
            last_item.clone_from(item);
        }
    }
    out
}
