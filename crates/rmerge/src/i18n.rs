use std::env;

/// Supported UI languages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lang {
    EnUs,
    ZhCn,
}

impl Lang {
    /// Detects language from explicit CLI override, `RMERGE_LANG`, `LC_ALL`, `LC_MESSAGES`, or `LANG`.
    pub fn detect(cli_override: Option<&str>) -> Self {
        if let Some(code) = cli_override {
            return Self::from_code(code);
        }
        for var in ["RMERGE_LANG", "LC_ALL", "LC_MESSAGES", "LANG"] {
            if let Ok(val) = env::var(var)
                && !val.is_empty()
            {
                return Self::from_code(&val);
            }
        }
        Self::EnUs
    }

    pub fn from_code(code: &str) -> Self {
        let low = code.to_ascii_lowercase();
        if low.starts_with("zh") {
            Self::ZhCn
        } else {
            Self::EnUs
        }
    }
}

/// Static message catalog for Simplified Chinese and English.
#[derive(Debug, Clone, Copy)]
pub struct Text {
    pub lang: Lang,
}

impl Text {
    pub const fn new(lang: Lang) -> Self {
        Self { lang }
    }

    pub const fn pick(self, en: &'static str, zh: &'static str) -> &'static str {
        match self.lang {
            Lang::EnUs => en,
            Lang::ZhCn => zh,
        }
    }

    pub const fn header_plan(self) -> &'static str {
        self.pick("Merge Plan", "安装与更新计划")
    }

    pub const fn nothing_to_merge(self) -> &'static str {
        self.pick(
            "Nothing to merge; all target packages are already up to date.",
            "无需安装或更新，目标软件包均已是最新状态。",
        )
    }

    pub const fn ask_confirm(self) -> &'static str {
        self.pick(
            "Proceed with these packages? [Y/n] ",
            "确认继续执行以上操作？[Y/n] ",
        )
    }

    pub const fn cancelled(self) -> &'static str {
        self.pick("Operation cancelled.", "操作已取消。")
    }

    pub const fn sync_done(self) -> &'static str {
        self.pick("Repositories synchronized", "仓库同步完成")
    }

    pub const fn cache_rebuilt(self) -> &'static str {
        self.pick("Metadata index rebuilt", "元数据索引重建完成")
    }

    pub const fn search_header(self) -> &'static str {
        self.pick("Search Results", "搜索结果")
    }

    pub const fn search_empty(self) -> &'static str {
        self.pick("No matching packages found.", "未找到匹配的软件包。")
    }

    pub const fn info_header(self) -> &'static str {
        self.pick("System & Portage Configuration", "系统与 Portage 配置概览")
    }

    pub const fn depclean_header(self) -> &'static str {
        self.pick("Depclean Candidates", "可清理的孤立软件包")
    }

    pub const fn depclean_empty(self) -> &'static str {
        self.pick("No unused packages to clean.", "没有可清理的孤立软件包。")
    }

    pub const fn unmask_hint_header(self) -> &'static str {
        self.pick(
            "Suggested /etc/portage configuration changes:",
            "建议添加到 /etc/portage 的配置变更：",
        )
    }

    pub const fn config_protect_notice(self) -> &'static str {
        self.pick(
            "Protected configuration files need review (run dispatch-conf or etc-update):",
            "存在受保护的配置文件需要合并（请运行 dispatch-conf 或 etc-update）：",
        )
    }

    pub const fn preserved_libs_notice(self) -> &'static str {
        self.pick(
            "Preserved shared libraries retained for existing binaries:",
            "以下共享库因仍被已安装程序依赖而保留：",
        )
    }

    pub const fn unmerge_header(self) -> &'static str {
        self.pick("Unmerge Plan", "卸载计划")
    }

    pub const fn installed_tag(self) -> &'static str {
        self.pick("installed", "已安装")
    }

    pub const fn fetching(self) -> &'static str {
        self.pick("Fetching", "下载源码")
    }

    pub const fn fetching_binpkg(self) -> &'static str {
        self.pick("Fetching binpkg", "下载二进制包")
    }

    pub const fn building(self) -> &'static str {
        self.pick("Building", "正在构建")
    }

    pub const fn packaging(self) -> &'static str {
        self.pick("Packaging", "打包二进制包")
    }

    pub const fn merging(self) -> &'static str {
        self.pick("Merging", "正在安装")
    }

    pub const fn preparing(self) -> &'static str {
        self.pick("Preparing", "准备中")
    }

    pub const fn done(self) -> &'static str {
        self.pick("Completed", "已完成")
    }

    pub const fn binhost_updated(self) -> &'static str {
        self.pick("updated", "已更新")
    }

    pub const fn binhost_up_to_date(self) -> &'static str {
        self.pick("up to date", "已是最新")
    }

    pub const fn binpkg_fallback_to_source(self) -> &'static str {
        self.pick(
            "binpkg unavailable, falling back to source build",
            "二进制包不可用，回退至源码构建",
        )
    }

    pub fn format_active_jobs(self, count: usize) -> String {
        match self.lang {
            Lang::EnUs => format!("{count} active"),
            Lang::ZhCn => format!("{count} 个并行任务"),
        }
    }

    pub fn format_removed_files(self, count: usize) -> String {
        match self.lang {
            Lang::EnUs => format!("{count} files"),
            Lang::ZhCn => format!("{count} 个文件"),
        }
    }

    pub fn format_sync_summary(self, repos: &str, ebuilds: usize, ms: f64) -> String {
        match self.lang {
            Lang::EnUs => format!(
                "{}: {repos} ({ebuilds} ebuilds, {ms:.1}ms)",
                self.sync_done()
            ),
            Lang::ZhCn => {
                format!(
                    "{}: {repos}（{ebuilds} 个 ebuild，{ms:.1}ms）",
                    self.sync_done()
                )
            }
        }
    }

    pub fn format_cache_rebuilt(self, ebuilds: usize, pkgs: usize, ms: f64) -> String {
        match self.lang {
            Lang::EnUs => format!(
                "{}: {ebuilds} ebuilds ({pkgs} packages) in {ms:.1}ms",
                self.cache_rebuilt()
            ),
            Lang::ZhCn => format!(
                "{}: {ebuilds} 个 ebuild（{pkgs} 个软件包），耗时 {ms:.1}ms",
                self.cache_rebuilt()
            ),
        }
    }

    pub const fn skipped_conflicts_header(self) -> &'static str {
        self.pick(
            "Skipped updates/rebuilds due to installed reverse-dependency conflicts:",
            "因与已安装包的反向依赖冲突而跳过以下更新/重装：",
        )
    }

    pub const fn use_changes_header(self) -> &'static str {
        self.pick(
            "The following USE changes are necessary to proceed (add to /etc/portage/package.use):",
            "继续操作需要以下 USE 变更（请添加到 /etc/portage/package.use）：",
        )
    }

    pub const fn req_use_header(self) -> &'static str {
        self.pick(
            "The following REQUIRED_USE constraints are unsatisfied:",
            "以下软件包的 REQUIRED_USE 约束未满足：",
        )
    }

    pub const fn missing_deps_header(self) -> &'static str {
        self.pick(
            "The following required dependencies were not found in configured repositories:",
            "以下必需依赖在已配置的仓库中未找到：",
        )
    }

    pub const fn error_label(self) -> &'static str {
        self.pick("error", "错误")
    }

    pub fn format_summary(
        self,
        total: usize,
        new_c: usize,
        up_c: usize,
        re_c: usize,
        ms: f64,
    ) -> String {
        match self.lang {
            Lang::EnUs => format!(
                "Total: {total} packages ({new_c} new, {up_c} upgrades, {re_c} reinstalls) | resolved in {ms:.1}ms"
            ),
            Lang::ZhCn => format!(
                "共计：{total} 个软件包（新增 {new_c}，更新 {up_c}，重装 {re_c}）| 求解耗时 {ms:.1}ms"
            ),
        }
    }

    pub fn format_index_stats(
        self,
        ebuilds: usize,
        pkgs: usize,
        installed: usize,
        ms: f64,
    ) -> String {
        match self.lang {
            Lang::EnUs => format!(
                "Indexed {ebuilds} ebuilds ({pkgs} packages), {installed} installed in VDB ({ms:.1}ms)"
            ),
            Lang::ZhCn => format!(
                "已加载 {ebuilds} 个 ebuild（{pkgs} 个软件包），VDB 已安装 {installed} 个（{ms:.1}ms）"
            ),
        }
    }
}
