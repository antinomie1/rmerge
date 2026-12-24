use std::fmt;
use std::str::FromStr;

use compact_str::CompactString;
use rkyv::{Archive, Deserialize, Serialize};

use crate::{PmsError, Version};

/// Category + Package + Version identifier (e.g. `sys-apps/coreutils-9.12-r1`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Archive, Serialize, Deserialize)]
pub struct Cpv {
    pub category: CompactString,
    pub package: CompactString,
    pub version: Version,
}

impl Cpv {
    /// Returns `"category/package"`.
    pub fn key(&self) -> CompactString {
        let mut s = CompactString::with_capacity(self.category.len() + 1 + self.package.len());
        s.push_str(&self.category);
        s.push('/');
        s.push_str(&self.package);
        s
    }

    /// Returns `PF` (`package-version`).
    pub fn pf(&self) -> String {
        format!("{}-{}", self.package, self.version)
    }

    /// Returns `P` (`package-version_without_revision`).
    pub fn p(&self) -> String {
        format!("{}-{}", self.package, self.version.without_revision())
    }
}

impl fmt::Display for Cpv {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}-{}", self.category, self.package, self.version)
    }
}

impl FromStr for Cpv {
    type Err = PmsError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let Some((cat, pv)) = s.split_once('/') else {
            return Err(PmsError::InvalidCpv(s.to_owned()));
        };
        if !is_valid_category(cat) {
            return Err(PmsError::InvalidCpv(s.to_owned()));
        }
        let (pkg, ver) = split_pv(pv).ok_or_else(|| PmsError::InvalidCpv(s.to_owned()))?;
        Ok(Self {
            category: CompactString::new(cat),
            package: CompactString::new(pkg),
            version: ver,
        })
    }
}

/// Package `SLOT` value (`slot` and optional `subslot`, e.g. `0/3.14`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Archive, Serialize, Deserialize)]
pub struct Slot {
    pub slot: CompactString,
    pub subslot: Option<CompactString>,
}

impl Slot {
    pub fn new(slot: impl Into<CompactString>, subslot: Option<CompactString>) -> Self {
        Self {
            slot: slot.into(),
            subslot,
        }
    }

    /// Effective subslot per PMS: equals `slot` when explicit subslot is omitted.
    pub fn effective_subslot(&self) -> &str {
        self.subslot.as_deref().unwrap_or(self.slot.as_str())
    }
}

impl Default for Slot {
    fn default() -> Self {
        Self {
            slot: CompactString::const_new("0"),
            subslot: None,
        }
    }
}

impl fmt::Display for Slot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.slot)?;
        if let Some(sub) = &self.subslot {
            write!(f, "/{sub}")?;
        }
        Ok(())
    }
}

impl FromStr for Slot {
    type Err = PmsError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let s = s.trim();
        if s.is_empty() {
            return Err(PmsError::InvalidSlot(s.to_owned()));
        }
        if let Some((slot, sub)) = s.split_once('/') {
            if !is_valid_slot_name(slot) || !is_valid_slot_name(sub) {
                return Err(PmsError::InvalidSlot(s.to_owned()));
            }
            Ok(Self {
                slot: CompactString::new(slot),
                subslot: Some(CompactString::new(sub)),
            })
        } else {
            if !is_valid_slot_name(s) {
                return Err(PmsError::InvalidSlot(s.to_owned()));
            }
            Ok(Self {
                slot: CompactString::new(s),
                subslot: None,
            })
        }
    }
}

/// Slot dependency specifier (`:slot`, `:slot/subslot`, `:=`, `:*`, `:slot=`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Archive, Serialize, Deserialize)]
pub enum SlotDep {
    /// `:*` — any slot matches, no subslot rebuild binding.
    Any,
    /// `:=` — any slot matches, binds to built subslot for rebuild detection.
    SubslotRebuild,
    /// `:slot`, `:slot/subslot`, `:slot=`, or `:slot/subslot=`.
    Exact {
        slot: CompactString,
        subslot: Option<CompactString>,
        rebuild: bool,
    },
}

impl SlotDep {
    pub fn matches(&self, target: &Slot) -> bool {
        match self {
            Self::Any | Self::SubslotRebuild => true,
            Self::Exact { slot, subslot, .. } => {
                target.slot == *slot
                    && subslot
                        .as_deref()
                        .is_none_or(|sub| target.effective_subslot() == sub)
            }
        }
    }

    pub const fn triggers_rebuild(&self) -> bool {
        matches!(
            self,
            Self::SubslotRebuild | Self::Exact { rebuild: true, .. }
        )
    }
}

impl fmt::Display for SlotDep {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Any => f.write_str(":*"),
            Self::SubslotRebuild => f.write_str(":="),
            Self::Exact {
                slot,
                subslot,
                rebuild,
            } => {
                write!(f, ":{slot}")?;
                if let Some(sub) = subslot {
                    write!(f, "/{sub}")?;
                }
                if *rebuild {
                    f.write_str("=")?;
                }
                Ok(())
            }
        }
    }
}

/// Blocker strength on a dependency atom.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Archive, Serialize, Deserialize)]
pub enum Blocker {
    #[default]
    None,
    /// `!atom` — weak blocker (temporary overlap allowed during merge).
    Weak,
    /// `!!atom` — strong blocker (must unmerge before merging).
    Strong,
}

/// Version comparison operator on an atom.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Archive, Serialize, Deserialize)]
pub enum VersionOp {
    Lt,
    Le,
    Eq,
    /// `=cat/pkg-1.2*`
    EqWildcard,
    /// `~cat/pkg-1.2` (ignores revision)
    Tilde,
    Ge,
    Gt,
}

impl VersionOp {
    pub fn matches(self, candidate: &Version, constraint: &Version) -> bool {
        match self {
            Self::Lt => candidate < constraint,
            Self::Le => candidate <= constraint,
            Self::Eq => candidate == constraint,
            Self::EqWildcard => candidate.matches_wildcard(constraint),
            Self::Tilde => candidate.without_revision() == constraint.without_revision(),
            Self::Ge => candidate >= constraint,
            Self::Gt => candidate > constraint,
        }
    }

    pub const fn prefix_str(self) -> &'static str {
        match self {
            Self::Lt => "<",
            Self::Le => "<=",
            Self::Eq | Self::EqWildcard => "=",
            Self::Tilde => "~",
            Self::Ge => ">=",
            Self::Gt => ">",
        }
    }
}

/// USE dependency operator inside `[...]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Archive, Serialize, Deserialize)]
pub enum UseDepOp {
    /// `flag` — must be enabled.
    Enabled,
    /// `-flag` — must be disabled.
    Disabled,
    /// `flag=` — same state as parent package's flag.
    Equal,
    /// `!flag=` — opposite state to parent package's flag.
    NotEqual,
    /// `flag?` — if parent has flag enabled, target must have flag enabled.
    Conditional,
    /// `!flag?` — if parent has flag disabled, target must have flag disabled.
    ConditionalNegated,
}

/// Default state when the target package does not declare the flag in `IUSE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Archive, Serialize, Deserialize)]
pub enum UseDepDefault {
    Enabled,
    Disabled,
}

/// Single USE constraint entry inside `[...]`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Archive, Serialize, Deserialize)]
pub struct UseDep {
    pub flag: CompactString,
    pub op: UseDepOp,
    pub default: Option<UseDepDefault>,
}

impl UseDep {
    /// Evaluates whether `target_state` satisfies this USE constraint given `parent_enabled`.
    /// `target_state` is `None` when the flag is absent from the target's `IUSE`.
    pub fn is_satisfied(&self, target_state: Option<bool>, parent_enabled: bool) -> bool {
        let Some(effective) =
            target_state.or_else(|| self.default.map(|d| matches!(d, UseDepDefault::Enabled)))
        else {
            return false;
        };
        match self.op {
            UseDepOp::Enabled => effective,
            UseDepOp::Disabled => !effective,
            UseDepOp::Equal => effective == parent_enabled,
            UseDepOp::NotEqual => effective != parent_enabled,
            UseDepOp::Conditional => !parent_enabled || effective,
            UseDepOp::ConditionalNegated => parent_enabled || !effective,
        }
    }
}

impl fmt::Display for UseDep {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.op {
            UseDepOp::Disabled => write!(f, "-{}", self.flag)?,
            UseDepOp::NotEqual | UseDepOp::ConditionalNegated => write!(f, "!{}", self.flag)?,
            _ => f.write_str(&self.flag)?,
        }
        if let Some(def) = self.default {
            f.write_str(match def {
                UseDepDefault::Enabled => "(+)",
                UseDepDefault::Disabled => "(-)",
            })?;
        }
        match self.op {
            UseDepOp::Equal | UseDepOp::NotEqual => f.write_str("=")?,
            UseDepOp::Conditional | UseDepOp::ConditionalNegated => f.write_str("?")?,
            _ => {}
        }
        Ok(())
    }
}

/// Full Gentoo package dependency atom (PMS Section 8.3).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Archive, Serialize, Deserialize)]
pub struct Atom {
    pub blocker: Blocker,
    pub op: Option<VersionOp>,
    pub category: CompactString,
    pub package: CompactString,
    pub version: Option<Version>,
    pub slot: Option<SlotDep>,
    pub repo: Option<CompactString>,
    pub use_deps: Vec<UseDep>,
}

impl Atom {
    /// Returns `"category/package"`.
    pub fn key(&self) -> CompactString {
        let mut s = CompactString::with_capacity(self.category.len() + 1 + self.package.len());
        s.push_str(&self.category);
        s.push('/');
        s.push_str(&self.package);
        s
    }

    pub const fn is_blocker(&self) -> bool {
        !matches!(self.blocker, Blocker::None)
    }

    /// Checks whether a concrete package (CPV + slot + repo) matches this atom
    /// (ignoring blocker polarity and USE constraints).
    pub fn matches_pkg(&self, cpv: &Cpv, slot: &Slot, repo: Option<&str>) -> bool {
        if !glob_match(&self.category, &cpv.category) {
            return false;
        }
        if !glob_match(&self.package, &cpv.package) {
            return false;
        }
        if let (Some(op), Some(ver)) = (self.op, &self.version)
            && !op.matches(&cpv.version, ver)
        {
            return false;
        }
        if let Some(slot_dep) = &self.slot
            && !slot_dep.matches(slot)
        {
            return false;
        }
        if let Some(req_repo) = &self.repo
            && repo != Some(req_repo.as_str())
        {
            return false;
        }
        true
    }
}

impl fmt::Display for Atom {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.blocker {
            Blocker::None => {}
            Blocker::Weak => f.write_str("!")?,
            Blocker::Strong => f.write_str("!!")?,
        }
        if let Some(op) = self.op {
            f.write_str(op.prefix_str())?;
        }
        write!(f, "{}/{}", self.category, self.package)?;
        if let Some(ver) = &self.version {
            write!(f, "-{ver}")?;
        }
        if matches!(self.op, Some(VersionOp::EqWildcard)) {
            f.write_str("*")?;
        }
        if let Some(slot) = &self.slot {
            write!(f, "{slot}")?;
        }
        if let Some(repo) = &self.repo {
            write!(f, "::{repo}")?;
        }
        if !self.use_deps.is_empty() {
            f.write_str("[")?;
            for (i, u) in self.use_deps.iter().enumerate() {
                if i > 0 {
                    f.write_str(",")?;
                }
                write!(f, "{u}")?;
            }
            f.write_str("]")?;
        }
        Ok(())
    }
}

impl FromStr for Atom {
    type Err = PmsError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let mut s = raw.trim();
        if s.is_empty() {
            return Err(PmsError::InvalidAtom(raw.to_owned()));
        }

        // 1. Blocker prefix
        let blocker = if let Some(rest) = s.strip_prefix("!!") {
            s = rest;
            Blocker::Strong
        } else if let Some(rest) = s.strip_prefix('!') {
            s = rest;
            Blocker::Weak
        } else {
            Blocker::None
        };

        // 2. USE dependency block `[...]` at end
        let mut use_deps = Vec::new();
        if let Some(open) = s.rfind('[') {
            if !s.ends_with(']') {
                return Err(PmsError::InvalidAtom(raw.to_owned()));
            }
            let inner = &s[open + 1..s.len() - 1];
            if inner.is_empty() {
                return Err(PmsError::InvalidAtom(raw.to_owned()));
            }
            for item in inner.split(',') {
                use_deps.push(parse_use_dep(item, raw)?);
            }
            s = &s[..open];
        }

        // 3. Repository specifier `::repo`
        let repo = if let Some((head, r)) = s.rsplit_once("::") {
            if r.is_empty() {
                return Err(PmsError::InvalidAtom(raw.to_owned()));
            }
            s = head;
            Some(CompactString::new(r))
        } else {
            None
        };

        // 4. Slot specifier `:slot`
        let slot = if let Some((head, sl)) = s.rsplit_once(':') {
            s = head;
            Some(parse_slot_dep(sl, raw)?)
        } else {
            None
        };

        // 5. Version operator prefix
        let (mut op, rest) = if let Some(r) = s.strip_prefix("<=") {
            (Some(VersionOp::Le), r)
        } else if let Some(r) = s.strip_prefix(">=") {
            (Some(VersionOp::Ge), r)
        } else if let Some(r) = s.strip_prefix('<') {
            (Some(VersionOp::Lt), r)
        } else if let Some(r) = s.strip_prefix('>') {
            (Some(VersionOp::Gt), r)
        } else if let Some(r) = s.strip_prefix('~') {
            (Some(VersionOp::Tilde), r)
        } else if let Some(r) = s.strip_prefix('=') {
            (Some(VersionOp::Eq), r)
        } else {
            (None, s)
        };
        s = rest;

        // Wildcard `=cat/pkg-1.2*`
        if matches!(op, Some(VersionOp::Eq))
            && let Some(stripped) = s.strip_suffix('*')
        {
            op = Some(VersionOp::EqWildcard);
            s = stripped;
        }

        // 6. Category / package (-version)
        let Some((cat, pkg_part)) = s.split_once('/') else {
            return Err(PmsError::InvalidAtom(raw.to_owned()));
        };
        if !cat.contains('*') && !is_valid_category(cat) {
            return Err(PmsError::InvalidAtom(raw.to_owned()));
        }

        let (package, version) = if op.is_some() {
            let (p, v) = split_pv(pkg_part).ok_or_else(|| PmsError::InvalidAtom(raw.to_owned()))?;
            (CompactString::new(p), Some(v))
        } else {
            if !pkg_part.contains('*') && !is_valid_pkg_name(pkg_part) {
                return Err(PmsError::InvalidAtom(raw.to_owned()));
            }
            (CompactString::new(pkg_part), None)
        };

        Ok(Self {
            blocker,
            op,
            category: CompactString::new(cat),
            package,
            version,
            slot,
            repo,
            use_deps,
        })
    }
}

fn parse_slot_dep(sl: &str, raw: &str) -> Result<SlotDep, PmsError> {
    match sl {
        "*" => Ok(SlotDep::Any),
        "=" => Ok(SlotDep::SubslotRebuild),
        other => {
            let (body, rebuild) = match other.strip_suffix('=') {
                Some(b) => (b, true),
                None => (other, false),
            };
            let parsed: Slot = body
                .parse()
                .map_err(|_| PmsError::InvalidAtom(raw.to_owned()))?;
            Ok(SlotDep::Exact {
                slot: parsed.slot,
                subslot: parsed.subslot,
                rebuild,
            })
        }
    }
}

fn parse_use_dep(item: &str, raw: &str) -> Result<UseDep, PmsError> {
    let mut s = item;
    let neg_bang = s.starts_with('!');
    if neg_bang {
        s = &s[1..];
    }
    let neg_minus = !neg_bang && s.starts_with('-');
    if neg_minus {
        s = &s[1..];
    }

    let has_eq_op = s.ends_with('=');
    let has_cond_op = !has_eq_op && s.ends_with('?');
    if has_eq_op || has_cond_op {
        s = &s[..s.len() - 1];
    }

    let default = if let Some(rest) = s.strip_suffix("(+)") {
        s = rest;
        Some(UseDepDefault::Enabled)
    } else if let Some(rest) = s.strip_suffix("(-)") {
        s = rest;
        Some(UseDepDefault::Disabled)
    } else {
        None
    };

    if s.is_empty() || !is_valid_use_flag(s) {
        return Err(PmsError::InvalidAtom(raw.to_owned()));
    }

    let op = match (neg_bang, neg_minus, has_eq_op, has_cond_op) {
        (false, false, false, false) => UseDepOp::Enabled,
        (false, true, false, false) => UseDepOp::Disabled,
        (false, false, true, false) => UseDepOp::Equal,
        (true, false, true, false) => UseDepOp::NotEqual,
        (false, false, false, true) => UseDepOp::Conditional,
        (true, false, false, true) => UseDepOp::ConditionalNegated,
        _ => return Err(PmsError::InvalidAtom(raw.to_owned())),
    };

    Ok(UseDep {
        flag: CompactString::new(s),
        op,
        default,
    })
}

/// Splits a `package-version` string (e.g. `gtk+-3.24.43-r1`) into `(package, Version)`.
pub fn split_pv(pv: &str) -> Option<(&str, Version)> {
    let bytes = pv.as_bytes();
    // Search from left for `-<digit>` where the suffix parses as a valid PMS Version.
    // Note: a revision `-rN` starts with 'r', not a digit, so scanning `-<digit>` naturally
    // finds the boundary between package name and version!
    let mut idx = 0;
    while idx < bytes.len() {
        if bytes[idx] == b'-' && idx + 1 < bytes.len() && bytes[idx + 1].is_ascii_digit() {
            let pkg = &pv[..idx];
            let ver_str = &pv[idx + 1..];
            if is_valid_pkg_name(pkg)
                && let Ok(ver) = ver_str.parse::<Version>()
            {
                return Some((pkg, ver));
            }
        }
        idx += 1;
    }
    None
}

pub fn is_valid_category(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.is_empty() || matches!(bytes[0], b'-' | b'.' | b'+') {
        return false;
    }
    bytes
        .iter()
        .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'+' | b'.' | b'-'))
}

pub fn is_valid_pkg_name(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.is_empty() || matches!(bytes[0], b'-' | b'+') {
        return false;
    }
    if !bytes
        .iter()
        .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'+' | b'-'))
    {
        return false;
    }
    // PMS 3.1.2: package name must not end in a hyphen followed by anything resembling a version.
    if let Some((_, tail)) = s.rsplit_once('-')
        && tail.parse::<Version>().is_ok()
    {
        return false;
    }
    true
}

pub fn is_valid_slot_name(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.is_empty() || matches!(bytes[0], b'-' | b'.' | b'+') {
        return false;
    }
    bytes
        .iter()
        .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'+' | b'.' | b'-'))
}

pub fn is_valid_use_flag(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.is_empty() || !bytes[0].is_ascii_alphanumeric() {
        return false;
    }
    bytes
        .iter()
        .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'+' | b'@' | b'-'))
}

/// Fast `*` wildcard glob matcher for Portage `package.*` atoms (e.g. `dev-qt/*`, `*/*`).
fn glob_match(pattern: &str, text: &str) -> bool {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_complex_atoms() {
        let a: Atom = ">=dev-libs/openssl-3.0.10:0/3=[static-libs(-)?,-bindist]"
            .parse()
            .unwrap();
        assert_eq!(a.blocker, Blocker::None);
        assert_eq!(a.op, Some(VersionOp::Ge));
        assert_eq!(a.category, "dev-libs");
        assert_eq!(a.package, "openssl");
        assert_eq!(a.version.as_ref().unwrap().to_string(), "3.0.10");
        assert_eq!(
            a.slot,
            Some(SlotDep::Exact {
                slot: "0".into(),
                subslot: Some("3".into()),
                rebuild: true,
            })
        );
        assert_eq!(a.use_deps.len(), 2);
        assert_eq!(
            a.to_string(),
            ">=dev-libs/openssl-3.0.10:0/3=[static-libs(-)?,-bindist]"
        );
    }

    #[test]
    fn parse_cpv_with_dashes() {
        let cpv: Cpv = "x11-libs/gtk+-3.24.43-r1".parse().unwrap();
        assert_eq!(cpv.category, "x11-libs");
        assert_eq!(cpv.package, "gtk+");
        assert_eq!(cpv.version.to_string(), "3.24.43-r1");
    }

    #[test]
    fn parse_blockers_and_repo() {
        let a: Atom = "!!sys-apps/sysvinit::gentoo".parse().unwrap();
        assert_eq!(a.blocker, Blocker::Strong);
        assert_eq!(a.repo.as_deref(), Some("gentoo"));
        assert_eq!(a.to_string(), "!!sys-apps/sysvinit::gentoo");
    }
}
