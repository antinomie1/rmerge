use std::io::{self, Write};
use std::path::PathBuf;

use compact_str::CompactString;
use owo_colors::{OwoColorize, Stream, Style};
use rmerge_config::PortageConfig;
use rmerge_fetch::{BinHostSyncReport, BinHostSyncStatus};
use rmerge_repo::{EbuildRecord, RepoIndex, Vdb};
use rmerge_solver::{
    ActionKind, ConflictReport, DepcleanPlan, MergePlan, PlannedAction, SuggestionKind,
    UnmaskSuggestion,
};

use crate::i18n::{Lang, Text};

/// Writes a line to stdout, exiting cleanly without panicking on `BrokenPipe` (e.g. `| head`).
fn out_line(line: &str) {
    let mut out = io::stdout().lock();
    if let Err(e) = writeln!(out, "{line}")
        && e.kind() == io::ErrorKind::BrokenPipe
    {
        std::process::exit(0);
    }
}

fn styled_out(text: &str, style: Style) -> String {
    format!(
        "{}",
        text.if_supports_color(Stream::Stdout, |t| t.style(style))
    )
}

fn styled_err(text: &str, style: Style) -> String {
    format!(
        "{}",
        text.if_supports_color(Stream::Stderr, |t| t.style(style))
    )
}

/// Renders a clean, modern horizontal section title.
pub fn print_section(title: &str) {
    out_line(&format!(
        "\n{} {}",
        styled_out("==", Style::new().cyan().bold()),
        styled_out(title, Style::new().bold())
    ));
}

/// Renders an error banner cleanly to stderr.
pub fn print_error(t: Text, msg: &str) {
    eprintln!(
        "{}: {msg}",
        styled_err(t.error_label(), Style::new().red().bold())
    );
}

/// Prints a unified success status line (`  [ok] ...`) to stdout.
pub fn print_ok(msg: &str) {
    out_line(&format!(
        "  {} {msg}",
        styled_out("[ok]", Style::new().green().bold())
    ));
}

/// Prints a unified warning line (`  [!] ...`) to stderr.
pub fn print_warn(msg: &str) {
    eprintln!(
        "  {} {msg}",
        styled_err("[!]", Style::new().yellow().bold())
    );
}

/// Prints a unified removal line (`  [-] ...`) to stdout.
pub fn print_removed(item: &str, detail: Option<&str>) {
    match detail {
        Some(d) => out_line(&format!(
            "  {} {} {}",
            styled_out("[-]", Style::new().red().bold()),
            styled_out(item, Style::new().bold()),
            styled_out(&format!("({d})"), Style::new().dimmed())
        )),
        None => out_line(&format!(
            "  {} {item}",
            styled_out("[-]", Style::new().red().bold())
        )),
    }
}

/// Formats a byte size cleanly for human-readable status output.
pub fn format_human_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.2} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.2} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

/// Prints unified bilingual status lines for remote binhost `Packages` index syncs.
pub fn print_binhost_sync_reports(reports: &[BinHostSyncReport], t: Text) {
    for r in reports {
        match &r.status {
            BinHostSyncStatus::Updated(bytes) => {
                print_ok(&format!(
                    "binhost {}: {} ({}) <- {}",
                    styled_out(&r.repo, Style::new().bold()),
                    t.binhost_updated(),
                    format_human_bytes(*bytes),
                    styled_out(&r.uri, Style::new().dimmed())
                ));
            }
            BinHostSyncStatus::NotModified => {
                print_ok(&format!(
                    "binhost {}: {} {}",
                    styled_out(&r.repo, Style::new().bold()),
                    t.binhost_up_to_date(),
                    styled_out(&format!("({})", r.uri), Style::new().dimmed())
                ));
            }
            BinHostSyncStatus::Cached => {}
            BinHostSyncStatus::Failed(err) => {
                print_warn(&format!("binhost {} ({}): {err}", r.repo, r.uri));
            }
        }
    }
}

/// Renders the resolved merge plan in a modern, aligned Portage-familiar format.
pub fn print_merge_plan(plan: &MergePlan, elapsed_ms: f64, verbose: bool, tree: bool, t: Text) {
    if plan.actions.is_empty() {
        out_line(&styled_out(t.nothing_to_merge(), Style::new().green()));
        return;
    }

    print_section(t.header_plan());

    if tree {
        print_plan_tree(&plan.actions, verbose);
    } else {
        for action in &plan.actions {
            print_action_row(action, verbose, 0);
        }
    }

    for b in &plan.blockers {
        out_line(&format!(
            "  {} {b}",
            styled_out("[B]", Style::new().red().bold())
        ));
    }

    if !plan.skipped_conflicts.is_empty() {
        out_line("");
        out_line(&format!(
            "  {}",
            styled_out(t.skipped_conflicts_header(), Style::new().yellow().bold())
        ));
        for sc in &plan.skipped_conflicts {
            out_line(&format!(
                "    - {} (kept {}; {} requires {})",
                sc.candidate, sc.installed, sc.required_by, sc.atom
            ));
        }
    }

    out_line("");
    let summary = t.format_summary(
        plan.total_packages,
        plan.new_count,
        plan.upgrade_count,
        plan.reinstall_count,
        elapsed_ms,
    );
    out_line(&format!(
        "  {}",
        styled_out(&summary, Style::new().dimmed())
    ));
}

fn print_plan_tree(actions: &[PlannedAction], verbose: bool) {
    use rustc_hash::{FxHashMap, FxHashSet};

    fn walk<'a>(
        action: &'a PlannedAction,
        by_cpv: &FxHashMap<&'a rmerge_pms::Cpv, &'a PlannedAction>,
        visited: &mut FxHashSet<&'a rmerge_pms::Cpv>,
        depth: usize,
        verbose: bool,
    ) {
        if !visited.insert(&action.cpv) {
            return;
        }
        print_action_row(action, verbose, depth);
        for dep_cpv in &action.build_deps {
            if let Some(dep_action) = by_cpv.get(dep_cpv) {
                walk(dep_action, by_cpv, visited, depth + 1, verbose);
            }
        }
    }

    let by_cpv: FxHashMap<&rmerge_pms::Cpv, &PlannedAction> =
        actions.iter().map(|a| (&a.cpv, a)).collect();
    let referenced: FxHashSet<&rmerge_pms::Cpv> =
        actions.iter().flat_map(|a| a.build_deps.iter()).collect();
    let mut visited: FxHashSet<&rmerge_pms::Cpv> = FxHashSet::default();

    // Print top-level roots (actions not depended on by another planned action) in reverse order.
    for action in actions.iter().rev() {
        if !referenced.contains(&action.cpv) {
            walk(action, &by_cpv, &mut visited, 0, verbose);
        }
    }
    for action in actions.iter().rev() {
        walk(action, &by_cpv, &mut visited, 0, verbose);
    }
}

fn print_action_row(action: &PlannedAction, verbose: bool, indent_level: usize) {
    let pad = "  ".repeat(indent_level);
    let badge = match action.kind {
        ActionKind::New => styled_out("[N ]", Style::new().green().bold()),
        ActionKind::NewSlot => styled_out("[NS]", Style::new().green().bold()),
        ActionKind::Upgrade => styled_out("[U ]", Style::new().cyan().bold()),
        ActionKind::Downgrade => styled_out("[UD]", Style::new().yellow().bold()),
        ActionKind::Reinstall => styled_out("[R ]", Style::new().blue().bold()),
    };

    let src_tag = styled_out(
        if action.is_binpkg { "bin" } else { "src" },
        Style::new().dimmed(),
    );
    let slot_suffix = if action.slot.slot == "0" && action.slot.subslot.is_none() {
        String::new()
    } else {
        styled_out(&format!(":{}", action.slot), Style::new().magenta())
    };

    let cat_slash = styled_out(&format!("{}/", action.cpv.category), Style::new().dimmed());
    let pv_bold = styled_out(
        &format!("{}-{}", action.cpv.package, action.cpv.version),
        Style::new().bold(),
    );
    let repo_tag = styled_out(&format!("::{}", action.repo), Style::new().dimmed());
    let bin_tag = action
        .binpkg_repo
        .as_deref()
        .map(|b| format!(" {}", styled_out(&format!("[{b}]"), Style::new().cyan())))
        .unwrap_or_default();

    out_line(&format!(
        "  {pad}{badge} {src_tag} {cat_slash}{pv_bold}{slot_suffix}  {repo_tag}{bin_tag}"
    ));

    if let Some(old) = &action.replacing
        && old.version != action.cpv.version
    {
        let diff = format!("[{} -> {}]", old.version, action.cpv.version);
        out_line(&format!(
            "          {pad}{}",
            styled_out(&diff, Style::new().dimmed())
        ));
    }

    if verbose && !action.iuse.is_empty() {
        let mut flags: Vec<&str> = action
            .iuse
            .iter()
            .map(|f| f.trim_start_matches(['+', '-']))
            .collect();
        flags.sort_unstable();
        flags.dedup();
        flags.sort_by_key(|flag| {
            let on = action.use_state.is_enabled(flag);
            let changed = action
                .old_use
                .as_ref()
                .is_some_and(|old| old.contains(*flag) != on);
            (!changed, !on, *flag)
        });

        let total_flags = flags.len();
        let mut rendered: Vec<String> = flags
            .into_iter()
            .take(20)
            .map(|flag| {
                let on = action.use_state.is_enabled(flag);
                let changed = action
                    .old_use
                    .as_ref()
                    .is_some_and(|old| old.contains(flag) != on);
                let star = if changed { "*" } else { "" };
                if on {
                    styled_out(&format!("{flag}{star}"), Style::new().red())
                } else {
                    styled_out(&format!("-{flag}{star}"), Style::new().blue())
                }
            })
            .collect();
        if total_flags > 20 {
            rendered.push(styled_out(
                &format!("(+{})", total_flags - 20),
                Style::new().dimmed(),
            ));
        }

        if !rendered.is_empty() {
            out_line(&format!("          USE=\"{}\"", rendered.join(" ")));
        }
    }
}

/// Prompts the user for `[Y/n]` confirmation.
pub fn prompt_confirm(t: Text) -> bool {
    print!(
        "\n{}",
        styled_out(t.ask_confirm(), Style::new().yellow().bold())
    );
    let _ = io::stdout().flush();
    let mut input = String::new();
    if io::stdin().read_line(&mut input).is_err() {
        return false;
    }
    let ans = input.trim().to_ascii_lowercase();
    ans.is_empty() || ans == "y" || ans == "yes"
}

/// Prints search results with installed version status and package description.
pub fn print_search_results(hits: &[&EbuildRecord], vdb: &Vdb, t: Text) {
    if hits.is_empty() {
        out_line(t.search_empty());
        return;
    }
    print_section(t.search_header());
    for rec in hits {
        let key = rec.cpv.key();
        let inst_ver = vdb
            .installed_for(&key)
            .map(|p| p.cpv.version.to_string())
            .collect::<Vec<_>>()
            .join(", ");

        let inst_badge = if inst_ver.is_empty() {
            String::new()
        } else {
            format!(
                " [{} {}]",
                styled_out(t.installed_tag(), Style::new().green()),
                styled_out(&inst_ver, Style::new().green().bold())
            )
        };

        out_line(&format!(
            "  {} {} {}{}",
            styled_out("*", Style::new().green().bold()),
            styled_out(&key, Style::new().bold()),
            styled_out(&rec.cpv.version.to_string(), Style::new().cyan()),
            inst_badge
        ));
        if !rec.meta.description.is_empty() {
            out_line(&format!(
                "    {}",
                styled_out(&rec.meta.description, Style::new().dimmed())
            ));
        }
    }
    out_line("");
}

/// Prints system & Portage configuration overview (`rmerge --info`).
pub fn print_info(config: &PortageConfig, index: &RepoIndex, vdb: &Vdb, t: Text) {
    print_section(t.info_header());
    let rows: &[(&str, String)] = &[
        ("rmerge", env!("CARGO_PKG_VERSION").to_owned()),
        ("ROOT", config.paths.root.display().to_string()),
        (
            "CONFIG_ROOT",
            config.paths.config_root.display().to_string(),
        ),
        ("DISTDIR", config.distdir.display().to_string()),
        ("PKGDIR", config.pkgdir.display().to_string()),
        ("PORTAGE_TMPDIR", config.tmpdir.display().to_string()),
        (
            "ACCEPT_KEYWORDS",
            config
                .accept_keywords
                .iter()
                .map(CompactString::as_str)
                .collect::<Vec<_>>()
                .join(" "),
        ),
        ("CFLAGS", config.var("CFLAGS").unwrap_or("").to_owned()),
        ("LDFLAGS", config.var("LDFLAGS").unwrap_or("").to_owned()),
        ("MAKEOPTS", config.var("MAKEOPTS").unwrap_or("").to_owned()),
        (
            "LC_MESSAGES",
            config.var("LC_MESSAGES").unwrap_or("").to_owned(),
        ),
        (
            "EMERGE_DEFAULT_OPTS",
            config.var("EMERGE_DEFAULT_OPTS").unwrap_or("").to_owned(),
        ),
        ("FEATURES", {
            let mut f: Vec<&str> = config.features.iter().map(CompactString::as_str).collect();
            f.sort_unstable();
            f.join(" ")
        }),
        ("INSTALL_MASK", config.install_mask.join(" ")),
        (
            "ACCEPT_LICENSE",
            config
                .accept_license
                .iter()
                .map(CompactString::as_str)
                .collect::<Vec<_>>()
                .join(" "),
        ),
        ("GENTOO_MIRRORS", config.gentoo_mirrors().join(" ")),
        (
            "BINREPOS",
            if config.binrepos.is_empty() {
                "(none)".to_owned()
            } else {
                config
                    .binrepos
                    .values()
                    .map(|b| {
                        let sig = if b.verify_signature { ", sig" } else { "" };
                        format!(
                            "{} (prio={}{sig}, {})",
                            b.name,
                            b.priority,
                            b.sync_uris.join(" ")
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("; ")
            },
        ),
        (
            "Repositories",
            config
                .repos
                .repos
                .values()
                .map(|r| format!("{} ({})", r.name, r.location.display()))
                .collect::<Vec<_>>()
                .join(", "),
        ),
        (
            "Indexed / VDB",
            format!(
                "{} ebuilds ({} pkgs) / {} installed",
                index.len(),
                index.package_count(),
                vdb.len()
            ),
        ),
    ];

    for (k, v) in rows {
        let label = format!("{k:<18}");
        out_line(&format!(
            "  {} {v}",
            styled_out(&label, Style::new().cyan().bold())
        ));
    }
    out_line("");
}

pub fn print_depclean(plan: &DepcleanPlan, t: Text) {
    if !plan.blocked.is_empty() {
        let hdr = match t.lang {
            Lang::EnUs => "Packages protected from depclean (still needed):",
            Lang::ZhCn => "以下软件包仍被依赖，无法清理：",
        };
        out_line(&format!(
            "\n  {}",
            styled_out(hdr, Style::new().yellow().bold())
        ));
        for b in &plan.blocked {
            out_line(&format!(
                "  {} {}",
                styled_out("*", Style::new().yellow().bold()),
                styled_out(&b.target.to_string(), Style::new().bold())
            ));
            for (dep, atom) in &b.needed_by {
                out_line(&format!(
                    "      {} {} ({atom})",
                    styled_out("<-", Style::new().dimmed()),
                    dep
                ));
            }
        }
    }

    if plan.removable.is_empty() {
        out_line(&styled_out(t.depclean_empty(), Style::new().green()));
        return;
    }
    print_section(t.depclean_header());
    for cpv in &plan.removable {
        out_line(&format!(
            "  {} {cpv}",
            styled_out("[-]", Style::new().red().bold())
        ));
    }
    let summary = match t.lang {
        Lang::EnUs => format!(
            "Removable: {} | Protected: {}",
            plan.removable.len(),
            plan.protected_count
        ),
        Lang::ZhCn => format!(
            "可清理：{} 个 | 受保护：{} 个",
            plan.removable.len(),
            plan.protected_count
        ),
    };
    out_line(&format!(
        "\n  {}\n",
        styled_out(&summary, Style::new().dimmed())
    ));
}

pub fn print_unmask_suggestions(suggestions: &[UnmaskSuggestion], t: Text) {
    if suggestions.is_empty() {
        return;
    }
    eprintln!(
        "\n{}",
        styled_err(t.unmask_hint_header(), Style::new().yellow().bold())
    );
    for s in suggestions {
        let file = match s.kind {
            SuggestionKind::Keyword => "/etc/portage/package.accept_keywords",
            SuggestionKind::Mask => "/etc/portage/package.unmask",
            SuggestionKind::License => "/etc/portage/package.license",
            SuggestionKind::UseFlag => "/etc/portage/package.use",
        };
        eprintln!("  {file}: {}", s.detail);
    }
}

/// Renders a Portage-grade structured dependency conflict report (`package.use`, `REQUIRED_USE`,
/// masked/missing deps) in both English and Simplified Chinese.
pub fn print_conflict_report(report: &ConflictReport, t: Text) {
    let mut printed_structured = false;

    if !report.use_changes.is_empty() {
        printed_structured = true;
        eprintln!(
            "\n{}",
            styled_err(t.use_changes_header(), Style::new().yellow().bold())
        );
        for change in &report.use_changes {
            for parent in &change.required_by {
                eprintln!(
                    "  {}",
                    styled_err(&format!("# required by {parent}"), Style::new().dimmed())
                );
            }
            let mut flags = Vec::new();
            for f in &change.enable {
                flags.push(f.to_string());
            }
            for f in &change.disable {
                flags.push(format!("-{f}"));
            }
            eprintln!(
                "  {} {}",
                styled_err(&format!(">={}", change.cpv), Style::new().bold()),
                styled_err(&flags.join(" "), Style::new().green().bold())
            );
        }
    }

    if !report.required_use_violations.is_empty() {
        printed_structured = true;
        eprintln!(
            "\n{}",
            styled_err(t.req_use_header(), Style::new().red().bold())
        );
        for v in &report.required_use_violations {
            eprintln!(
                "  * {}::{}  USE=\"{}\"",
                styled_err(&v.cpv.to_string(), Style::new().bold()),
                v.repo,
                v.enabled_flags
                    .iter()
                    .map(CompactString::as_str)
                    .collect::<Vec<_>>()
                    .join(" ")
            );
            eprintln!(
                "    REQUIRED_USE: {}",
                styled_err(&v.expr, Style::new().yellow())
            );
            if let Some(parent) = &v.required_by {
                eprintln!(
                    "    {}",
                    styled_err(&format!("(required by {parent})"), Style::new().dimmed())
                );
            }
        }
    }

    if !report.unmask_suggestions.is_empty() {
        printed_structured = true;
        print_unmask_suggestions(&report.unmask_suggestions, t);
    }

    if !report.missing_deps.is_empty() {
        printed_structured = true;
        eprintln!(
            "\n{}",
            styled_err(t.missing_deps_header(), Style::new().red().bold())
        );
        for (parent, atom) in &report.missing_deps {
            if let Some(p) = parent {
                eprintln!("  * {atom} (required by {p})");
            } else {
                eprintln!("  * {atom}");
            }
        }
    }

    if !printed_structured && !report.summary.is_empty() {
        eprintln!("\n{}", report.summary);
    }
    eprintln!();
}

pub fn print_post_merge_notices(protected: &[PathBuf], preserved: &[PathBuf], t: Text) {
    if !protected.is_empty() {
        out_line(&format!(
            "\n{}",
            styled_out(t.config_protect_notice(), Style::new().yellow().bold())
        ));
        for p in protected {
            out_line(&format!("  * {}", p.display()));
        }
    }
    if !preserved.is_empty() {
        out_line(&format!(
            "\n{}",
            styled_out(t.preserved_libs_notice(), Style::new().yellow().bold())
        ));
        for p in preserved {
            out_line(&format!("  * {}", p.display()));
        }
    }
}
