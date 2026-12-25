#![doc = "Portage `/etc/portage` configuration and Gentoo profile inheritance loader."]

pub mod license;
pub mod profile;
pub mod repos_conf;
pub mod shell_vars;
pub mod user_rules;

use std::path::{Path, PathBuf};

use compact_str::CompactString;
use indexmap::IndexMap;
use rmerge_pms::{Atom, Cpv, Slot};
use rustc_hash::{FxHashMap, FxHashSet};
use thiserror::Error;

pub use license::LicenseGroups;
pub use profile::ProfileStack;
pub use repos_conf::{BinRepoConfig, RepoConfig, ReposConfig};
pub use user_rules::{AtomRule, UserRules};

/// Default CLI options parsed from `EMERGE_DEFAULT_OPTS` in `/etc/portage/make.conf`.
#[derive(Debug, Clone, Default)]
pub struct EmergeDefaultOpts {
    pub jobs: Option<usize>,
    pub load_average: Option<f64>,
    pub quiet_build: bool,
    pub ask: bool,
    pub verbose: bool,
    pub with_bdeps: bool,
    pub usepkg: bool,
    pub usepkgonly: bool,
    pub getbinpkg: bool,
    pub getbinpkgonly: bool,
    pub binpkg_respect_use: Option<bool>,
    pub buildpkg: bool,
    pub keep_going: bool,
    pub usepkg_exclude: Vec<Atom>,
    pub getbinpkg_exclude: Vec<Atom>,
}

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("profile error: {0}")]
    Profile(String),
    #[error("parse error in {path}: {msg}")]
    Parse { path: PathBuf, msg: String },
}

/// Standard Portage filesystem locations rooted at `root` and `config_root`.
#[derive(Debug, Clone)]
pub struct PortagePaths {
    pub root: PathBuf,
    pub config_root: PathBuf,
}

impl Default for PortagePaths {
    fn default() -> Self {
        Self {
            root: PathBuf::from("/"),
            config_root: PathBuf::from("/"),
        }
    }
}

impl PortagePaths {
    pub fn new(root: impl Into<PathBuf>, config_root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            config_root: config_root.into(),
        }
    }

    pub fn etc_portage(&self) -> PathBuf {
        self.config_root.join("etc/portage")
    }

    pub fn vdb_dir(&self) -> PathBuf {
        self.root.join("var/db/pkg")
    }

    pub fn world_file(&self) -> PathBuf {
        self.root.join("var/lib/portage/world")
    }

    pub fn world_sets_file(&self) -> PathBuf {
        self.root.join("var/lib/portage/world_sets")
    }

    pub fn preserved_libs_file(&self) -> PathBuf {
        self.root.join("var/lib/portage/preserved_libs_registry")
    }

    pub fn rmerge_cache_dir(&self) -> PathBuf {
        self.root.join("var/cache/rmerge")
    }
}

/// Effective USE flag evaluation result for a specific package.
#[derive(Debug, Clone, Default)]
pub struct EffectiveUse {
    pub enabled: FxHashSet<CompactString>,
    pub forced: FxHashSet<CompactString>,
    pub masked: FxHashSet<CompactString>,
}

impl EffectiveUse {
    pub fn is_enabled(&self, flag: &str) -> bool {
        self.enabled.contains(flag)
    }
}

/// Resolved Portage configuration combining profile hierarchy, `make.conf`, `repos.conf`,
/// and `/etc/portage/package.*` overrides.
#[derive(Debug, Clone)]
pub struct PortageConfig {
    pub paths: PortagePaths,
    pub repos: ReposConfig,
    pub binrepos: IndexMap<CompactString, BinRepoConfig>,
    pub profile: ProfileStack,
    pub vars: FxHashMap<String, String>,
    pub rules: UserRules,
    pub global_use_enabled: FxHashSet<CompactString>,
    pub global_use_disabled: FxHashSet<CompactString>,
    /// Lowercase `USE_EXPAND` prefixes (e.g. `"l10n_"`, `"video_cards_"`) explicitly configured
    /// in `make.defaults` / `make.conf`, which implicitly disable unlisted flags of that group.
    pub defined_use_expand_prefixes: Vec<CompactString>,
    pub implicit_iuse: FxHashSet<CompactString>,
    pub accept_keywords: Vec<CompactString>,
    pub accept_license: Vec<CompactString>,
    pub license_groups: LicenseGroups,
    pub thirdparty_mirrors: FxHashMap<CompactString, Vec<String>>,
    pub features: FxHashSet<CompactString>,
    /// Features explicitly disabled via `-<feature>` (e.g. `-sandbox`, `-binpkg-request-signature`).
    pub disabled_features: FxHashSet<CompactString>,
    pub emerge_defaults: EmergeDefaultOpts,
    pub install_mask: Vec<String>,
    pub config_protect: Vec<String>,
    pub config_protect_mask: Vec<String>,
    pub collision_ignore: Vec<String>,
    pub uninstall_ignore: Vec<String>,
    pub distdir: PathBuf,
    pub pkgdir: PathBuf,
    pub tmpdir: PathBuf,
}

impl PortageConfig {
    /// Loads full Portage configuration from `paths` strictly following Portage's layering order:
    /// `make.globals` -> profile `make.defaults` -> `/etc/portage/make.conf` -> process environment.
    pub fn load(paths: PortagePaths) -> Result<Self, ConfigError> {
        let repos = ReposConfig::load(&paths)?;
        let profile = ProfileStack::load(&paths, &repos)?;

        // Layer 1: `/usr/share/portage/config/make.globals` (or standard Portage defaults in minimal roots).
        let mut vars: FxHashMap<String, String> = FxHashMap::default();
        let make_globals = paths
            .config_root
            .join("usr/share/portage/config/make.globals");
        if make_globals.is_file() {
            shell_vars::load_profile_defaults_into(&make_globals, &mut vars)?;
        } else {
            // Minimal test/chroot root without Portage installed: seed essential defaults.
            vars.insert(
                "FEATURES".to_owned(),
                "binpkg-multi-instance parallel-fetch preserve-libs protect-owned sandbox network-sandbox"
                    .to_owned(),
            );
            vars.insert("CONFIG_PROTECT".to_owned(), "/etc".to_owned());
            vars.insert("CONFIG_PROTECT_MASK".to_owned(), "/etc/env.d".to_owned());
            vars.insert(
                "COLLISION_IGNORE".to_owned(),
                "/lib/modules/* *.py[co] *$py.class".to_owned(),
            );
            vars.insert("UNINSTALL_IGNORE".to_owned(), "/lib/modules/*".to_owned());
        }

        // Layer 2: Profile `make.defaults` stacked incrementally on top of `make.globals`.
        for (k, v) in &profile.vars {
            if matches!(
                k.as_str(),
                "USE"
                    | "USE_EXPAND"
                    | "USE_EXPAND_HIDDEN"
                    | "USE_EXPAND_IMPLICIT"
                    | "USE_EXPAND_UNPREFIXED"
                    | "ACCEPT_KEYWORDS"
                    | "ACCEPT_LICENSE"
                    | "ACCEPT_PROPERTIES"
                    | "ACCEPT_RESTRICT"
                    | "FEATURES"
                    | "INSTALL_MASK"
                    | "CONFIG_PROTECT"
                    | "CONFIG_PROTECT_MASK"
                    | "COLLISION_IGNORE"
                    | "UNINSTALL_IGNORE"
                    | "IUSE_IMPLICIT"
                    | "PROFILE_ONLY_VARIABLES"
                    | "ENV_UNSET"
            ) && let Some(prev) = vars.get(k)
                && !prev.is_empty()
                && !v.is_empty()
            {
                vars.insert(k.clone(), format!("{prev} {v}"));
            } else {
                vars.insert(k.clone(), v.clone());
            }
        }

        // Layer 3: `/etc/portage/make.conf` (file or directory), or legacy `/etc/make.conf`.
        // Track which variables were explicitly set by the user in `make.conf` / environment.
        let mut user_vars = FxHashMap::default();
        let make_conf = paths.etc_portage().join("make.conf");
        if make_conf.exists() {
            shell_vars::load_profile_defaults_into(&make_conf, &mut vars)?;
            let _ = shell_vars::load_file_into(&make_conf, &mut user_vars);
        } else {
            let legacy = paths.config_root.join("etc/make.conf");
            if legacy.exists() {
                shell_vars::load_profile_defaults_into(&legacy, &mut vars)?;
                let _ = shell_vars::load_file_into(&legacy, &mut user_vars);
            }
        }

        // Layer 4: Process environment overrides (incremental for Portage incremental vars).
        for key in [
            "USE",
            "ACCEPT_KEYWORDS",
            "ACCEPT_LICENSE",
            "ACCEPT_PROPERTIES",
            "ACCEPT_RESTRICT",
            "FEATURES",
            "INSTALL_MASK",
            "CONFIG_PROTECT",
            "CONFIG_PROTECT_MASK",
            "COLLISION_IGNORE",
            "UNINSTALL_IGNORE",
            "EMERGE_DEFAULT_OPTS",
            "GENTOO_MIRRORS",
            "PORTAGE_BINHOST",
            "BINPKG_GPG_VERIFY_GPG_HOME",
            "BINPKG_GPG_VERIFY_GPG_DIR",
            "BINPKG_COMPRESS",
            "MAKEOPTS",
            "CFLAGS",
            "CXXFLAGS",
            "FCFLAGS",
            "FFLAGS",
            "LDFLAGS",
            "DISTDIR",
            "PKGDIR",
            "PORTAGE_TMPDIR",
        ] {
            if let Ok(env_val) = std::env::var(key) {
                if matches!(
                    key,
                    "USE"
                        | "ACCEPT_KEYWORDS"
                        | "ACCEPT_LICENSE"
                        | "ACCEPT_PROPERTIES"
                        | "ACCEPT_RESTRICT"
                        | "FEATURES"
                        | "INSTALL_MASK"
                        | "CONFIG_PROTECT"
                        | "CONFIG_PROTECT_MASK"
                        | "COLLISION_IGNORE"
                        | "UNINSTALL_IGNORE"
                        | "EMERGE_DEFAULT_OPTS"
                ) {
                    let prev = vars.get(key).cloned().unwrap_or_default();
                    vars.insert(key.to_owned(), format!("{prev} {env_val}"));
                } else {
                    vars.insert(key.to_owned(), env_val);
                }
            }
        }

        let binrepos =
            repos_conf::load_binrepos(&paths, vars.get("PORTAGE_BINHOST").map(String::as_str))?;

        let rules = UserRules::load(&paths.etc_portage())?;

        // Resolve incremental global USE (consuming `-*` only at global scope, never wiping IUSE +defaults).
        let mut global_use_enabled = FxHashSet::default();
        let mut global_use_disabled = FxHashSet::default();
        let raw_global_use = vars.get("USE").map_or("", String::as_str);
        for tok in raw_global_use.split_whitespace() {
            if tok == "-*" {
                global_use_enabled.clear();
                global_use_disabled.clear();
            } else if let Some(neg) = tok.strip_prefix('-') {
                let c = CompactString::new(neg);
                global_use_enabled.remove(&c);
                global_use_disabled.insert(c);
            } else {
                let c = CompactString::new(tok);
                global_use_disabled.remove(&c);
                global_use_enabled.insert(c);
            }
        }

        // Expand USE_EXPAND variables (e.g. PYTHON_TARGETS, ABI_X86, L10N, VIDEO_CARDS).
        let mut implicit_iuse = FxHashSet::default();
        let mut defined_use_expand_prefixes = Vec::new();
        if let Some(arch) = vars.get("ARCH") {
            let a = CompactString::new(arch.trim());
            if !a.is_empty() {
                implicit_iuse.insert(a.clone());
                global_use_enabled.insert(a);
            }
        }
        if let Some(imp) = vars.get("IUSE_IMPLICIT") {
            for f in imp.split_whitespace() {
                implicit_iuse.insert(CompactString::new(f));
            }
        }
        if let Some(expand_list) = vars.get("USE_EXPAND") {
            let implicit_expands: FxHashSet<&str> = vars
                .get("USE_EXPAND_IMPLICIT")
                .map(|s| s.split_whitespace().collect())
                .unwrap_or_default();
            for var_name in expand_list.split_whitespace() {
                if let Some(vals) = vars.get(var_name) {
                    let prefix = var_name.to_ascii_lowercase();
                    // Only user-specified USE_EXPAND vars (make.conf / env) implicitly disable
                    // unlisted ebuild `+flag` defaults (e.g. L10N in make.conf vs LUA_SINGLE_TARGET
                    // only in profile make.defaults).
                    if user_vars.contains_key(var_name) || std::env::var_os(var_name).is_some() {
                        defined_use_expand_prefixes.push(CompactString::from(format!("{prefix}_")));
                    }
                    let is_imp = implicit_expands.contains(var_name);
                    for v in vals.split_whitespace() {
                        if let Some(neg) = v.strip_prefix('-') {
                            let flag = CompactString::from(format!("{prefix}_{neg}"));
                            global_use_enabled.remove(&flag);
                            global_use_disabled.insert(flag);
                        } else {
                            let flag = CompactString::from(format!("{prefix}_{v}"));
                            global_use_disabled.remove(&flag);
                            global_use_enabled.insert(flag.clone());
                            if is_imp {
                                implicit_iuse.insert(flag);
                            }
                        }
                    }
                }
            }
        }

        let emerge_defaults =
            parse_emerge_default_opts(vars.get("EMERGE_DEFAULT_OPTS").map_or("", String::as_str));

        let accept_keywords = vars.get("ACCEPT_KEYWORDS").map_or_else(
            || vec![CompactString::const_new("amd64")],
            |s| s.split_whitespace().map(CompactString::new).collect(),
        );

        let accept_license = vars.get("ACCEPT_LICENSE").map_or_else(
            || {
                vec![
                    CompactString::const_new("-*"),
                    CompactString::const_new("@FREE"),
                ]
            },
            |s| s.split_whitespace().map(CompactString::new).collect(),
        );

        let (license_groups, thirdparty_mirrors) = repos.main().map_or_else(
            || (LicenseGroups::default(), FxHashMap::default()),
            |main| {
                let profiles_dir = main.location.join("profiles");
                (
                    LicenseGroups::load(&profiles_dir.join("license_groups")),
                    license::load_thirdparty_mirrors(&profiles_dir.join("thirdpartymirrors")),
                )
            },
        );

        let (features, disabled_features) =
            parse_incremental_set_with_negated(vars.get("FEATURES").map_or("", String::as_str));

        let mut install_mask: Vec<String> = vars
            .get("INSTALL_MASK")
            .map(|s| s.split_whitespace().map(ToOwned::to_owned).collect())
            .unwrap_or_default();
        if features.contains("nodoc") && !install_mask.iter().any(|m| m == "/usr/share/doc") {
            install_mask.push("/usr/share/doc".to_owned());
        }
        if features.contains("noman") && !install_mask.iter().any(|m| m == "/usr/share/man") {
            install_mask.push("/usr/share/man".to_owned());
        }
        if features.contains("noinfo") && !install_mask.iter().any(|m| m == "/usr/share/info") {
            install_mask.push("/usr/share/info".to_owned());
        }

        let config_protect =
            parse_incremental_vec(vars.get("CONFIG_PROTECT").map_or("/etc", String::as_str));
        let config_protect_mask =
            parse_incremental_vec(vars.get("CONFIG_PROTECT_MASK").map_or("", String::as_str));
        let collision_ignore =
            parse_incremental_vec(vars.get("COLLISION_IGNORE").map_or("", String::as_str));
        let uninstall_ignore =
            parse_incremental_vec(vars.get("UNINSTALL_IGNORE").map_or("", String::as_str));

        let distdir = PathBuf::from(
            vars.get("DISTDIR")
                .map_or("/var/cache/distfiles", String::as_str),
        );
        let pkgdir = PathBuf::from(
            vars.get("PKGDIR")
                .map_or("/var/cache/binpkgs", String::as_str),
        );
        let tmpdir = PathBuf::from(
            vars.get("PORTAGE_TMPDIR")
                .map_or("/var/tmp", String::as_str),
        );

        Ok(Self {
            paths,
            repos,
            binrepos,
            profile,
            vars,
            rules,
            global_use_enabled,
            global_use_disabled,
            defined_use_expand_prefixes,
            implicit_iuse,
            accept_keywords,
            accept_license,
            license_groups,
            thirdparty_mirrors,
            features,
            disabled_features,
            emerge_defaults,
            install_mask,
            config_protect,
            config_protect_mask,
            collision_ignore,
            uninstall_ignore,
            distdir,
            pkgdir,
            tmpdir,
        })
    }

    pub fn has_feature(&self, feat: &str) -> bool {
        self.features.contains(feat)
    }

    /// Returns true if `-<feat>` was explicitly set in `FEATURES` (and not re-enabled afterwards).
    pub fn is_feature_disabled(&self, feat: &str) -> bool {
        self.disabled_features.contains(feat)
    }

    pub fn var(&self, name: &str) -> Option<&str> {
        self.vars.get(name).map(String::as_str)
    }

    /// Returns configured `GENTOO_MIRRORS` strictly in the exact order written in `make.conf`.
    pub fn gentoo_mirrors(&self) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(raw) = self.vars.get("GENTOO_MIRRORS") {
            for tok in raw.split_whitespace() {
                if !out.iter().any(|x| x == tok) {
                    out.push(tok.to_owned());
                }
            }
        }
        out
    }

    /// Directory containing `OpenPGP` keys for verifying signed GPKG binary packages.
    pub fn binpkg_gpg_dir(&self) -> PathBuf {
        self.vars
            .get("BINPKG_GPG_VERIFY_GPG_HOME")
            .or_else(|| self.vars.get("BINPKG_GPG_VERIFY_GPG_DIR"))
            .map_or_else(|| self.paths.etc_portage().join("gnupg"), PathBuf::from)
    }

    /// Evaluates whether a package is masked by profile or `/etc/portage/package.mask`
    /// (unless unmasked by `/etc/portage/package.unmask`).
    pub fn is_masked(&self, cpv: &Cpv, slot: &Slot, repo: Option<&str>) -> bool {
        let masked_by_profile = self
            .profile
            .package_mask
            .iter()
            .any(|a| a.matches_pkg(cpv, slot, repo));
        let masked_by_user = self
            .rules
            .package_mask
            .iter()
            .any(|a| a.matches_pkg(cpv, slot, repo));
        if !(masked_by_profile || masked_by_user) {
            return false;
        }
        !self
            .rules
            .package_unmask
            .iter()
            .any(|a| a.matches_pkg(cpv, slot, repo))
    }

    /// Checks whether any package keyword satisfies `ACCEPT_KEYWORDS` + `package.accept_keywords`.
    pub fn is_keyword_accepted(
        &self,
        cpv: &Cpv,
        slot: &Slot,
        repo: Option<&str>,
        pkg_keywords: &[CompactString],
    ) -> bool {
        let mut accepted: Vec<&str> = self
            .accept_keywords
            .iter()
            .map(CompactString::as_str)
            .collect();
        for rule in &self.rules.package_accept_keywords {
            if rule.atom.matches_pkg(cpv, slot, repo) {
                if rule.values.is_empty() {
                    // Empty entry in package.accept_keywords implies ~arch for current arch.
                    for kw in &self.accept_keywords {
                        if !kw.starts_with('~') && !kw.starts_with('-') {
                            accepted.push("~*");
                        }
                    }
                } else {
                    for v in &rule.values {
                        accepted.push(v.as_str());
                    }
                }
            }
        }

        // Handle live/unkeyworded `**` acceptance.
        if accepted.contains(&"**") {
            return true;
        }
        if pkg_keywords.is_empty() {
            return false;
        }

        // Per PMS: `-*` only excludes unlisted arches; explicit positive keywords still match.
        for kw in pkg_keywords {
            let k = kw.as_str();
            if k.starts_with('-') {
                continue;
            }
            if accepted.contains(&k) {
                return true;
            }
            // Stable keyword `amd64` is also accepted when `~amd64` or `*` is accepted.
            if !k.starts_with('~') {
                if accepted.contains(&"*") {
                    return true;
                }
                if accepted.iter().any(|a| a.strip_prefix('~') == Some(k)) {
                    return true;
                }
            } else if accepted.contains(&"~*") {
                return true;
            }
        }
        false
    }

    /// Returns true if `cpv` is considered stable-keyworded under PMS Section 5.2.10
    /// (i.e. `use.stable.mask` and `use.stable.force` apply).
    pub fn is_stable_keyworded(
        &self,
        cpv: &Cpv,
        slot: &Slot,
        repo: Option<&str>,
        pkg_keywords: &[CompactString],
    ) -> bool {
        let mut accepted: Vec<&str> = self
            .accept_keywords
            .iter()
            .map(CompactString::as_str)
            .collect();
        for rule in &self.rules.package_accept_keywords {
            if rule.atom.matches_pkg(cpv, slot, repo) {
                if rule.values.is_empty() {
                    accepted.push("~*");
                } else {
                    for v in &rule.values {
                        accepted.push(v.as_str());
                    }
                }
            }
        }
        // Stable use rules apply only when unstable keywords (~arch / ~* / **) are NOT accepted
        // and the ebuild carries an explicit stable keyword matching an accepted arch.
        let accepts_unstable = accepted.iter().any(|k| k.starts_with('~') || *k == "**");
        if accepts_unstable {
            return false;
        }
        pkg_keywords
            .iter()
            .any(|k| !k.starts_with('~') && !k.starts_with('-') && accepted.contains(&k.as_str()))
    }

    /// Returns true if `cpv` is excluded from local `--usepkg` binary package installation.
    pub fn is_usepkg_excluded(&self, cpv: &Cpv, slot: &Slot, repo: Option<&str>) -> bool {
        self.emerge_defaults
            .usepkg_exclude
            .iter()
            .any(|a| a.matches_pkg(cpv, slot, repo))
    }

    /// Returns true if `cpv` is excluded from binary package installation by `EMERGE_DEFAULT_OPTS`.
    pub fn is_binpkg_excluded(&self, cpv: &Cpv, slot: &Slot, repo: Option<&str>) -> bool {
        self.emerge_defaults
            .getbinpkg_exclude
            .iter()
            .chain(&self.emerge_defaults.usepkg_exclude)
            .any(|a| a.matches_pkg(cpv, slot, repo))
    }

    /// Evaluates `ACCEPT_LICENSE` + `/etc/portage/package.license` + `profiles/license_groups`.
    pub fn is_license_accepted(
        &self,
        cpv: &Cpv,
        slot: &Slot,
        repo: Option<&str>,
        license_expr: &str,
        eff_use: &EffectiveUse,
    ) -> bool {
        let mut tokens = self.accept_license.clone();
        for rule in &self.rules.package_license {
            if rule.atom.matches_pkg(cpv, slot, repo) {
                tokens.extend(rule.values.iter().cloned());
            }
        }
        self.license_groups
            .is_expr_accepted(license_expr, &tokens, |f| eff_use.is_enabled(f))
    }

    /// Returns true if `abs_path` matches any pattern in `COLLISION_IGNORE`.
    pub fn is_collision_ignored(&self, abs_path: &Path) -> bool {
        let p = abs_path.to_string_lossy();
        self.collision_ignore
            .iter()
            .any(|pat| match_install_mask_pattern(pat, &p))
    }

    /// Returns true if `abs_path` matches any pattern in `UNINSTALL_IGNORE`.
    pub fn is_uninstall_ignored(&self, abs_path: &Path) -> bool {
        let p = abs_path.to_string_lossy();
        self.uninstall_ignore
            .iter()
            .any(|pat| match_install_mask_pattern(pat, &p))
    }

    /// Checks whether an absolute logical path (e.g. `/usr/share/man/man1/foo.1`) is masked
    /// by `INSTALL_MASK` or `FEATURES="nodoc noman noinfo"`.
    pub fn is_install_masked(&self, abs_path: &Path) -> bool {
        if self.install_mask.is_empty() {
            return false;
        }
        let p = abs_path.to_string_lossy();
        let mut masked = false;
        for pat in &self.install_mask {
            if let Some(neg) = pat.strip_prefix('-') {
                if match_install_mask_pattern(neg, &p) {
                    masked = false;
                }
            } else if match_install_mask_pattern(pat, &p) {
                masked = true;
            }
        }
        masked
    }

    /// Computes effective USE flags for a package following PMS Section 11.1 precedence:
    /// `IUSE defaults` -> `USE_EXPAND implicit clear` -> `make.defaults/make.conf` ->
    /// `profile package.use` (+ `use.stable`) -> `user package.use` ->
    /// `use.force` (+ `use.stable.force`) -> `use.mask` (+ `use.stable.mask`).
    pub fn effective_use(
        &self,
        cpv: &Cpv,
        slot: &Slot,
        repo: Option<&str>,
        iuse: &[CompactString],
        keywords: &[CompactString],
    ) -> EffectiveUse {
        let is_stable = self.is_stable_keyworded(cpv, slot, repo, keywords);

        // 1. Implicit IUSE + declared IUSE defaults (`+flag` enables by default)
        let mut declared = self.implicit_iuse.clone();
        let mut enabled = FxHashSet::default();

        for raw in iuse {
            if let Some(f) = raw.strip_prefix('+') {
                let c = CompactString::new(f);
                declared.insert(c.clone());
                enabled.insert(c);
            } else if let Some(f) = raw.strip_prefix('-') {
                declared.insert(CompactString::new(f));
            } else {
                declared.insert(raw.clone());
            }
        }

        // 2. Explicitly configured USE_EXPAND groups implicitly disable unlisted flags
        //    (e.g. `L10N="en-US zh-CN"` disables `+l10n_af` defaults on packages).
        for prefix in &self.defined_use_expand_prefixes {
            enabled.retain(|f| !f.starts_with(prefix.as_str()));
        }

        // Apply resolved global USE (profile make.defaults + make.conf + USE_EXPAND + env)
        for f in &self.global_use_enabled {
            if declared.contains(f.as_str()) {
                enabled.insert(f.clone());
            }
        }
        for f in &self.global_use_disabled {
            enabled.remove(f.as_str());
        }

        let apply_tokens = |tokens: &[CompactString], target: &mut FxHashSet<CompactString>| {
            for tok in tokens {
                if tok == "-*" {
                    target.clear();
                } else if let Some(prefix_wild) =
                    tok.strip_prefix('-').and_then(|s| s.strip_suffix('*'))
                {
                    target.retain(|f| !f.starts_with(prefix_wild));
                } else if let Some(f) = tok.strip_prefix('-') {
                    target.remove(f);
                } else if declared.contains(tok.as_str()) {
                    target.insert(tok.clone());
                }
            }
        };

        // 3. Profile package.use (+ EAPI 9 use.stable / package.use.stable)
        if is_stable {
            for f in &self.profile.use_stable {
                if declared.contains(f.as_str()) {
                    enabled.insert(f.clone());
                }
            }
        }
        for rule in &self.profile.package_use {
            if rule.atom.matches_pkg(cpv, slot, repo) {
                apply_tokens(&rule.values, &mut enabled);
            }
        }
        if is_stable {
            for rule in &self.profile.package_use_stable {
                if rule.atom.matches_pkg(cpv, slot, repo) {
                    apply_tokens(&rule.values, &mut enabled);
                }
            }
        }

        // 4. User /etc/portage/package.use
        for rule in &self.rules.package_use {
            if rule.atom.matches_pkg(cpv, slot, repo) {
                apply_tokens(&rule.values, &mut enabled);
            }
        }

        // 5. Profile use.force + package.use.force (+ stable force when stable-keyworded)
        let mut forced = self.profile.use_force.clone();
        if is_stable {
            forced.extend(self.profile.use_stable_force.iter().cloned());
        }
        let apply_rule_set = |rules: &[AtomRule], set: &mut FxHashSet<CompactString>| {
            for rule in rules {
                if rule.atom.matches_pkg(cpv, slot, repo) {
                    for v in &rule.values {
                        if let Some(neg) = v.strip_prefix('-') {
                            set.remove(neg);
                        } else {
                            set.insert(v.clone());
                        }
                    }
                }
            }
        };
        apply_rule_set(&self.profile.package_use_force, &mut forced);
        if is_stable {
            apply_rule_set(&self.profile.package_use_stable_force, &mut forced);
        }
        for f in &forced {
            if declared.contains(f.as_str()) {
                enabled.insert(f.clone());
            }
        }

        // 6. Profile use.mask + package.use.mask (+ stable mask; mask overrides force per PMS)
        let mut masked = self.profile.use_mask.clone();
        if is_stable {
            masked.extend(self.profile.use_stable_mask.iter().cloned());
        }
        apply_rule_set(&self.profile.package_use_mask, &mut masked);
        if is_stable {
            apply_rule_set(&self.profile.package_use_stable_mask, &mut masked);
        }
        for m in &masked {
            enabled.remove(m.as_str());
        }

        EffectiveUse {
            enabled,
            forced,
            masked,
        }
    }

    /// Checks whether an absolute target path (e.g. `/etc/hosts`) is protected by `CONFIG_PROTECT`.
    pub fn is_config_protected(&self, abs_path: &Path) -> bool {
        let p = abs_path.to_string_lossy();
        let in_protect = self
            .config_protect
            .iter()
            .filter(|e| !e.starts_with('-'))
            .any(|prefix| path_under(&p, prefix));
        if !in_protect {
            return false;
        }
        !self
            .config_protect_mask
            .iter()
            .filter(|e| !e.starts_with('-'))
            .any(|prefix| path_under(&p, prefix))
    }

    /// Returns profile `*system` atoms.
    pub fn system_atoms(&self) -> &[Atom] {
        &self.profile.system_packages
    }
}

fn path_under(path: &str, prefix: &str) -> bool {
    let prefix = prefix.trim_end_matches('/');
    path == prefix || path.starts_with(&format!("{prefix}/"))
}

fn match_install_mask_pattern(pat: &str, abs_path: &str) -> bool {
    if pat.starts_with('/') {
        let clean = pat.trim_end_matches('/');
        if clean.contains('*') {
            simple_glob(clean, abs_path)
        } else {
            path_under(abs_path, clean)
        }
    } else {
        let fname = abs_path.rsplit('/').next().unwrap_or(abs_path);
        simple_glob(pat, fname)
    }
}

fn simple_glob(pattern: &str, text: &str) -> bool {
    if pattern == "*" {
        return true;
    }
    if !pattern.contains('*') {
        return pattern == text;
    }
    let parts: Vec<&str> = pattern.split('*').collect();
    let mut rest = text;
    if let Some(first) = parts.first()
        && !first.is_empty()
    {
        let Some(after) = rest.strip_prefix(first) else {
            return false;
        };
        rest = after;
    }
    if let Some(last) = parts.last()
        && !last.is_empty()
    {
        let Some(before) = rest.strip_suffix(last) else {
            return false;
        };
        rest = before;
    }
    for mid in &parts[1..parts.len().saturating_sub(1)] {
        if mid.is_empty() {
            continue;
        }
        let Some(idx) = rest.find(mid) else {
            return false;
        };
        rest = &rest[idx + mid.len()..];
    }
    true
}

fn parse_emerge_default_opts(opts: &str) -> EmergeDefaultOpts {
    let mut out = EmergeDefaultOpts::default();
    let mut tokens = opts.split_whitespace().peekable();
    while let Some(tok) = tokens.next() {
        if let Some(v) = tok.strip_prefix("--jobs=") {
            out.jobs = v.parse().ok();
        } else if tok == "--jobs" || tok == "-j" {
            if let Some(&next) = tokens.peek()
                && let Ok(n) = next.parse::<usize>()
            {
                out.jobs = Some(n);
                tokens.next();
            } else {
                // Bare `--jobs` / `-j` means use all available CPUs (same as CLI `-j`).
                out.jobs = Some(0);
            }
        } else if let Some(v) = tok.strip_prefix("-j") {
            out.jobs = v.parse().ok();
        } else if let Some(v) = tok.strip_prefix("--load-average=") {
            out.load_average = v.parse().ok();
        } else if tok == "--load-average" || tok == "-l" {
            if let Some(&next) = tokens.peek()
                && let Ok(f) = next.parse::<f64>()
            {
                out.load_average = Some(f);
                tokens.next();
            }
        } else if let Some(v) = tok.strip_prefix("--usepkg-exclude=") {
            for item in v.split_whitespace() {
                if let Ok(a) = item.parse::<Atom>() {
                    out.usepkg_exclude.push(a);
                }
            }
        } else if tok == "--usepkg-exclude" {
            while let Some(&next) = tokens.peek() {
                if next.starts_with('-') {
                    break;
                }
                if let Ok(a) = next.parse::<Atom>() {
                    out.usepkg_exclude.push(a);
                }
                tokens.next();
            }
        } else if let Some(v) = tok.strip_prefix("--getbinpkg-exclude=") {
            for item in v.split_whitespace() {
                if let Ok(a) = item.parse::<Atom>() {
                    out.getbinpkg_exclude.push(a);
                }
            }
        } else if tok == "--getbinpkg-exclude" {
            while let Some(&next) = tokens.peek() {
                if next.starts_with('-') {
                    break;
                }
                if let Ok(a) = next.parse::<Atom>() {
                    out.getbinpkg_exclude.push(a);
                }
                tokens.next();
            }
        } else if matches!(tok, "--quiet-build" | "--quiet-build=y") {
            out.quiet_build = true;
        } else if tok == "--quiet-build=n" {
            out.quiet_build = false;
        } else if matches!(tok, "--ask" | "-a") {
            out.ask = true;
        } else if matches!(tok, "--verbose" | "-v") {
            out.verbose = true;
        } else if matches!(tok, "--with-bdeps" | "--with-bdeps=y") {
            out.with_bdeps = true;
        } else if matches!(tok, "--usepkg" | "-k") {
            out.usepkg = true;
        } else if matches!(tok, "--usepkgonly" | "-K") {
            out.usepkgonly = true;
            out.usepkg = true;
        } else if matches!(tok, "--getbinpkg" | "-g") {
            out.getbinpkg = true;
        } else if matches!(tok, "--getbinpkgonly" | "-G") {
            out.getbinpkgonly = true;
            out.getbinpkg = true;
        } else if matches!(tok, "--binpkg-respect-use" | "--binpkg-respect-use=y") {
            out.binpkg_respect_use = Some(true);
        } else if tok == "--binpkg-respect-use=n" {
            out.binpkg_respect_use = Some(false);
        } else if matches!(tok, "--buildpkg" | "-b") {
            out.buildpkg = true;
        } else if matches!(tok, "--keep-going" | "--keep-going=y") {
            out.keep_going = true;
        }
    }
    out
}

fn parse_incremental_set_with_negated(
    raw: &str,
) -> (FxHashSet<CompactString>, FxHashSet<CompactString>) {
    let mut enabled = FxHashSet::default();
    let mut disabled = FxHashSet::default();
    for tok in raw.split_whitespace() {
        if tok == "-*" {
            enabled.clear();
            disabled.clear();
        } else if let Some(neg) = tok.strip_prefix('-') {
            let c = CompactString::new(neg);
            enabled.remove(&c);
            disabled.insert(c);
        } else {
            let c = CompactString::new(tok);
            disabled.remove(&c);
            enabled.insert(c);
        }
    }
    (enabled, disabled)
}

fn parse_incremental_vec(raw: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for tok in raw.split_whitespace() {
        if tok == "-*" {
            out.clear();
        } else if let Some(neg) = tok.strip_prefix('-') {
            out.retain(|x| x != neg);
        } else if !out.iter().any(|x| x == tok) {
            out.push(tok.to_owned());
        }
    }
    out
}
