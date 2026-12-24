use std::fmt;
use std::str::FromStr;

use rkyv::{Archive, Deserialize, Serialize};

use crate::PmsError;

/// Gentoo Package Manager Specification EAPI versions (0 through 9).
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Default,
    Archive,
    Serialize,
    Deserialize,
)]
#[repr(u8)]
pub enum Eapi {
    Eapi0 = 0,
    Eapi1 = 1,
    Eapi2 = 2,
    Eapi3 = 3,
    Eapi4 = 4,
    Eapi5 = 5,
    Eapi6 = 6,
    Eapi7 = 7,
    #[default]
    Eapi8 = 8,
    Eapi9 = 9,
}

impl Eapi {
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    pub const fn has_slot_deps(self) -> bool {
        self.as_u8() >= 1
    }

    pub const fn has_use_deps(self) -> bool {
        self.as_u8() >= 2
    }

    pub const fn has_strong_blockers(self) -> bool {
        self.as_u8() >= 2
    }

    pub const fn has_use_dep_defaults(self) -> bool {
        self.as_u8() >= 4
    }

    pub const fn has_required_use(self) -> bool {
        self.as_u8() >= 4
    }

    pub const fn has_subslots(self) -> bool {
        self.as_u8() >= 5
    }

    pub const fn has_at_most_one_of(self) -> bool {
        self.as_u8() >= 5
    }

    pub const fn has_bdepend(self) -> bool {
        self.as_u8() >= 7
    }

    pub const fn has_idepend(self) -> bool {
        self.as_u8() >= 8
    }

    pub const fn accumulates_properties_and_restrict(self) -> bool {
        self.as_u8() >= 8
    }

    pub const fn has_dosym_relative(self) -> bool {
        self.as_u8() >= 8
    }

    pub const fn has_edo(self) -> bool {
        self.as_u8() >= 9
    }

    pub const fn has_pipestatus(self) -> bool {
        self.as_u8() >= 9
    }

    pub const fn has_ver_replacing(self) -> bool {
        self.as_u8() >= 9
    }

    pub const fn profile_inherits_top_eapi(self) -> bool {
        self.as_u8() >= 9
    }

    pub const fn exports_pm_vars(self) -> bool {
        self.as_u8() < 9
    }

    pub const fn bash_version(self) -> &'static str {
        match self.as_u8() {
            0..=5 => "3.2",
            6..=7 => "4.2",
            8 => "5.0",
            _ => "5.3",
        }
    }
}

impl fmt::Display for Eapi {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.as_u8())
    }
}

impl FromStr for Eapi {
    type Err = PmsError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim() {
            "0" => Ok(Self::Eapi0),
            "1" => Ok(Self::Eapi1),
            "2" => Ok(Self::Eapi2),
            "3" => Ok(Self::Eapi3),
            "4" => Ok(Self::Eapi4),
            "5" => Ok(Self::Eapi5),
            "6" => Ok(Self::Eapi6),
            "7" => Ok(Self::Eapi7),
            "8" => Ok(Self::Eapi8),
            "9" => Ok(Self::Eapi9),
            other => Err(PmsError::InvalidEapi(other.to_owned())),
        }
    }
}
