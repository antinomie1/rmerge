use std::cmp::Ordering;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::str::FromStr;

use rkyv::{Archive, Deserialize, Serialize};

use crate::PmsError;

/// PMS Section 3.2 version suffix kinds ordered per Algorithm 3.6.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Archive, Serialize, Deserialize,
)]
#[repr(u8)]
pub enum SuffixKind {
    Alpha = 0,
    Beta = 1,
    Pre = 2,
    Rc = 3,
    P = 4,
}

impl SuffixKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Alpha => "alpha",
            Self::Beta => "beta",
            Self::Pre => "pre",
            Self::Rc => "rc",
            Self::P => "p",
        }
    }
}

/// Version suffix such as `_rc1` or `_p20260101`.
#[derive(Debug, Clone, PartialEq, Eq, Archive, Serialize, Deserialize)]
pub struct Suffix {
    pub kind: SuffixKind,
    /// Raw numeric string preserved for exact formatting and arbitrary-precision comparison.
    pub number: Option<String>,
}

impl Ord for Suffix {
    fn cmp(&self, other: &Self) -> Ordering {
        self.kind.cmp(&other.kind).then_with(|| {
            let a = self.number.as_deref().unwrap_or("0");
            let b = other.number.as_deref().unwrap_or("0");
            cmp_uint_str(a, b)
        })
    }
}

impl PartialOrd for Suffix {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Hash for Suffix {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.kind.hash(state);
        trim_leading_zeros(self.number.as_deref().unwrap_or("0")).hash(state);
    }
}

/// PMS Section 3.2 package version with exact Algorithm 3.1-3.7 ordering.
#[derive(Debug, Clone, Archive, Serialize, Deserialize)]
pub struct Version {
    /// Dot-separated numeric components (raw digit strings for PMS leading-zero rules & big ints).
    pub numbers: Vec<String>,
    /// Optional single ASCII lowercase letter (`a`..=`z`).
    pub letter: Option<char>,
    /// Zero or more `_alpha`/`_beta`/`_pre`/`_rc`/`_p` suffixes.
    pub suffixes: Vec<Suffix>,
    /// Optional `-rN` revision digits (`None` compares equal to `-r0`).
    pub revision: Option<String>,
}

impl Version {
    /// Returns a version stripped of its revision (`-rN`), used by the `~` operator.
    #[must_use]
    pub fn without_revision(&self) -> Self {
        Self {
            numbers: self.numbers.clone(),
            letter: self.letter,
            suffixes: self.suffixes.clone(),
            revision: None,
        }
    }

    /// Returns true if the version has a non-zero revision.
    pub fn has_revision(&self) -> bool {
        self.revision
            .as_deref()
            .is_some_and(|r| !trim_leading_zeros(r).is_empty() && trim_leading_zeros(r) != "0")
    }

    /// Returns the revision string if present (e.g. `"r2"`).
    pub fn revision_str(&self) -> Option<&str> {
        self.revision.as_deref()
    }

    /// Matches PMS wildcard `=cat/pkg-1.2*`: prefix match on string representation before revision.
    pub fn matches_wildcard(&self, pattern: &Self) -> bool {
        let self_base = self.without_revision().to_string();
        let pat_base = pattern.without_revision().to_string();
        self_base.starts_with(&pat_base)
    }

    /// Returns the numeric part of revision (0 if absent).
    pub fn revision_digits(&self) -> &str {
        self.revision.as_deref().unwrap_or("0")
    }
}

impl PartialEq for Version {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for Version {}

impl Hash for Version {
    fn hash<H: Hasher>(&self, state: &mut H) {
        if let Some(first) = self.numbers.first() {
            trim_leading_zeros(first).hash(state);
        }
        for seg in self.numbers.iter().skip(1) {
            if seg.starts_with('0') {
                seg.trim_end_matches('0').hash(state);
            } else {
                trim_leading_zeros(seg).hash(state);
            }
        }
        self.letter.hash(state);
        self.suffixes.hash(state);
        trim_leading_zeros(self.revision_digits()).hash(state);
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> Ordering {
        // Algorithm 3.2 & 3.3: numeric components
        let n = self.numbers.len().min(other.numbers.len());
        for i in 0..n {
            let a = &self.numbers[i];
            let b = &other.numbers[i];
            let ord = if i == 0 {
                cmp_uint_str(a, b)
            } else if a.starts_with('0') || b.starts_with('0') {
                // PMS Algorithm 3.3: leading zero triggers lexicographical comparison
                // after stripping trailing zeros.
                a.trim_end_matches('0').cmp(b.trim_end_matches('0'))
            } else {
                cmp_uint_str(a, b)
            };
            if ord != Ordering::Equal {
                return ord;
            }
        }
        let ord = self.numbers.len().cmp(&other.numbers.len());
        if ord != Ordering::Equal {
            return ord;
        }

        // Algorithm 3.4: optional letter
        let ord = self.letter.cmp(&other.letter);
        if ord != Ordering::Equal {
            return ord;
        }

        // Algorithm 3.5 & 3.6: suffixes
        let m = self.suffixes.len().min(other.suffixes.len());
        for i in 0..m {
            let ord = self.suffixes[i].cmp(&other.suffixes[i]);
            if ord != Ordering::Equal {
                return ord;
            }
        }
        match self.suffixes.len().cmp(&other.suffixes.len()) {
            Ordering::Greater => {
                // Extra `_p` is newer than no suffix; others (`_alpha`..`_rc`) are older.
                return if self.suffixes[m].kind == SuffixKind::P {
                    Ordering::Greater
                } else {
                    Ordering::Less
                };
            }
            Ordering::Less => {
                return if other.suffixes[m].kind == SuffixKind::P {
                    Ordering::Less
                } else {
                    Ordering::Greater
                };
            }
            Ordering::Equal => {}
        }

        // Algorithm 3.7: revision
        cmp_uint_str(self.revision_digits(), other.revision_digits())
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, num) in self.numbers.iter().enumerate() {
            if i > 0 {
                f.write_str(".")?;
            }
            f.write_str(num)?;
        }
        if let Some(ch) = self.letter {
            write!(f, "{ch}")?;
        }
        for s in &self.suffixes {
            write!(f, "_{}", s.kind.as_str())?;
            if let Some(num) = &s.number {
                f.write_str(num)?;
            }
        }
        if let Some(rev) = &self.revision {
            write!(f, "-r{rev}")?;
        }
        Ok(())
    }
}

impl FromStr for Version {
    type Err = PmsError;

    fn from_str(input: &str) -> Result<Self, Self::Err> {
        let bytes = input.as_bytes();
        if bytes.is_empty() {
            return Err(PmsError::InvalidVersion(input.to_owned()));
        }

        let mut pos = 0;
        let mut numbers = Vec::with_capacity(4);

        loop {
            let start = pos;
            while pos < bytes.len() && bytes[pos].is_ascii_digit() {
                pos += 1;
            }
            if pos == start {
                return Err(PmsError::InvalidVersion(input.to_owned()));
            }
            numbers.push(input[start..pos].to_owned());
            if pos < bytes.len() && bytes[pos] == b'.' {
                pos += 1;
                continue;
            }
            break;
        }

        let letter = if pos < bytes.len() && bytes[pos].is_ascii_lowercase() {
            let ch = bytes[pos] as char;
            pos += 1;
            Some(ch)
        } else {
            None
        };

        let mut suffixes = Vec::new();
        while pos < bytes.len() && bytes[pos] == b'_' {
            pos += 1;
            let rest = &input[pos..];
            let (kind, len) = if rest.starts_with("alpha") {
                (SuffixKind::Alpha, 5)
            } else if rest.starts_with("beta") {
                (SuffixKind::Beta, 4)
            } else if rest.starts_with("pre") {
                (SuffixKind::Pre, 3)
            } else if rest.starts_with("rc") {
                (SuffixKind::Rc, 2)
            } else if rest.starts_with('p') {
                (SuffixKind::P, 1)
            } else {
                return Err(PmsError::InvalidVersion(input.to_owned()));
            };
            pos += len;

            let num_start = pos;
            while pos < bytes.len() && bytes[pos].is_ascii_digit() {
                pos += 1;
            }
            let number = (pos > num_start).then(|| input[num_start..pos].to_owned());
            suffixes.push(Suffix { kind, number });
        }

        let revision = if pos < bytes.len() {
            if !input[pos..].starts_with("-r") {
                return Err(PmsError::InvalidVersion(input.to_owned()));
            }
            pos += 2;
            let rev_start = pos;
            while pos < bytes.len() && bytes[pos].is_ascii_digit() {
                pos += 1;
            }
            if pos == rev_start || pos != bytes.len() {
                return Err(PmsError::InvalidVersion(input.to_owned()));
            }
            Some(input[rev_start..pos].to_owned())
        } else {
            None
        };

        Ok(Self {
            numbers,
            letter,
            suffixes,
            revision,
        })
    }
}

fn trim_leading_zeros(s: &str) -> &str {
    let trimmed = s.trim_start_matches('0');
    if trimmed.is_empty() { "0" } else { trimmed }
}

fn cmp_uint_str(a: &str, b: &str) -> Ordering {
    let a = trim_leading_zeros(a);
    let b = trim_leading_zeros(b);
    a.len().cmp(&b.len()).then_with(|| a.cmp(b))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(s: &str) -> Version {
        s.parse().expect("valid version")
    }

    #[test]
    fn pms_version_ordering() {
        assert!(v("1.0") < v("1.0.1"));
        assert!(v("1.0a") < v("1.0b"));
        assert!(v("1.0_alpha") < v("1.0_beta"));
        assert!(v("1.0_beta") < v("1.0_pre"));
        assert!(v("1.0_pre") < v("1.0_rc1"));
        assert!(v("1.0_rc1") < v("1.0"));
        assert!(v("1.0") < v("1.0_p1"));
        assert_eq!(v("1.0"), v("1.0-r0"));
        assert!(v("1.0-r0") < v("1.0-r1"));
        assert!(v("1.0-r2") < v("1.0-r10"));
        // Leading-zero fractional comparison (PMS 3.3): 1.02 < 1.1
        assert!(v("1.02") < v("1.1"));
        assert_eq!(v("1.010"), v("1.01"));
        assert!(v("1.02") < v("1.03"));
        // Huge integer support
        assert!(v("2026122499999999999999999") > v("2026122499999999999999998"));
    }

    #[test]
    fn roundtrip_display() {
        for s in ["1.2.3", "1.2.3a_rc1_p2-r5", "0.0.1_alpha", "9999"] {
            assert_eq!(v(s).to_string(), s);
        }
    }
}
