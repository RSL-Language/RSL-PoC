//! Lightweight semver: `MAJOR.MINOR.PATCH`, with caret/tilde/exact specs.
//!
//! Not a complete semver implementation — we don't track pre-release or
//! build metadata. Sufficient for v1; can be replaced by the `semver`
//! crate later without API churn.

use std::cmp::Ordering;
use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Version {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.major, self.minor, self.patch).cmp(&(other.major, other.minor, other.patch))
    }
}

impl Version {
    pub fn new(major: u64, minor: u64, patch: u64) -> Self {
        Self { major, minor, patch }
    }

    /// Parse a `MAJOR.MINOR.PATCH` triple. Tolerates a leading `v`.
    pub fn parse(s: &str) -> Option<Self> {
        let s = s.strip_prefix('v').unwrap_or(s);
        let parts: Vec<&str> = s.split('.').collect();
        let major = parts.first()?.parse::<u64>().ok()?;
        let minor = parts.get(1).map(|p| p.parse::<u64>().ok()).flatten().unwrap_or(0);
        let patch = parts.get(2).map(|p| p.parse::<u64>().ok()).flatten().unwrap_or(0);
        Some(Self { major, minor, patch })
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VersionReqOp {
    Caret,
    Tilde,
    Exact,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VersionReq {
    pub op: VersionReqOp,
    pub base: Version,
}

impl VersionReq {
    /// Parse a spec like `^1.2.3`, `~1.2`, `=1.2.3`, or bare `1.2.3` (which
    /// is treated as `^`).
    pub fn parse(s: &str) -> Option<Self> {
        let s = s.trim();
        let (op, rest) = if let Some(r) = s.strip_prefix('^') {
            (VersionReqOp::Caret, r)
        } else if let Some(r) = s.strip_prefix('~') {
            (VersionReqOp::Tilde, r)
        } else if let Some(r) = s.strip_prefix('=') {
            (VersionReqOp::Exact, r)
        } else {
            (VersionReqOp::Caret, s)
        };
        let base = Version::parse(rest.trim())?;
        Some(Self { op, base })
    }

    /// True when `v` satisfies the requirement.
    pub fn matches(&self, v: &Version) -> bool {
        match self.op {
            VersionReqOp::Exact => *v == self.base,
            VersionReqOp::Caret => {
                if v < &self.base {
                    return false;
                }
                if self.base.major == 0 {
                    v.major == 0 && v.minor == self.base.minor
                } else {
                    v.major == self.base.major
                }
            }
            VersionReqOp::Tilde => {
                if v < &self.base {
                    return false;
                }
                v.major == self.base.major && v.minor == self.base.minor
            }
        }
    }
}

impl fmt::Display for VersionReq {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let sym = match self.op {
            VersionReqOp::Caret => "^",
            VersionReqOp::Tilde => "~",
            VersionReqOp::Exact => "=",
        };
        write!(f, "{}{}", sym, self.base)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caret_matches() {
        let r = VersionReq::parse("^1.2.3").unwrap();
        assert!(r.matches(&Version::new(1, 2, 3)));
        assert!(r.matches(&Version::new(1, 9, 9)));
        assert!(!r.matches(&Version::new(2, 0, 0)));
        assert!(!r.matches(&Version::new(1, 2, 2)));
    }

    #[test]
    fn caret_zero_major() {
        // Per cargo: ^0.1.2 means >=0.1.2 <0.2.0
        let r = VersionReq::parse("^0.1.2").unwrap();
        assert!(r.matches(&Version::new(0, 1, 9)));
        assert!(!r.matches(&Version::new(0, 2, 0)));
    }

    #[test]
    fn tilde_matches() {
        let r = VersionReq::parse("~1.2").unwrap();
        assert!(r.matches(&Version::new(1, 2, 5)));
        assert!(!r.matches(&Version::new(1, 3, 0)));
    }

    #[test]
    fn exact_matches_only_itself() {
        let r = VersionReq::parse("=1.2.3").unwrap();
        assert!(r.matches(&Version::new(1, 2, 3)));
        assert!(!r.matches(&Version::new(1, 2, 4)));
    }

    #[test]
    fn parse_with_v_prefix() {
        let v = Version::parse("v1.2.3").unwrap();
        assert_eq!(v, Version::new(1, 2, 3));
    }
}
