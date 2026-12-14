//! The version comparison the contract uses.
//!
//! Deliberately smaller than `semver`: versions are `major.minor.patch` with an
//! optional `-tag`, and ranges are a space-separated list of comparators with
//! `^` and `~` shorthands. A version the parser does not understand is an error,
//! never a silent `true`, because the compatibility answer decides whether a
//! package is installed at all.

use std::fmt;

/// A parsed `major.minor.patch[-tag]` version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Version {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pub pre: Vec<String>,
}

impl Version {
    pub fn parse(raw: &str) -> Option<Self> {
        let raw = raw.trim();
        if raw.is_empty() || raw.len() > 64 {
            return None;
        }
        let (core, pre) = match raw.split_once('-') {
            Some((core, tail)) => (core, tail),
            None => (raw, ""),
        };
        let mut parts = core.split('.');
        let major = parse_number(parts.next()?)?;
        let minor = parse_number(parts.next()?)?;
        let patch = parse_number(parts.next()?)?;
        if parts.next().is_some() {
            return None;
        }
        let pre = if pre.is_empty() {
            Vec::new()
        } else {
            let mut identifiers = Vec::new();
            for piece in pre.split('.') {
                if piece.is_empty() || !piece.chars().all(|ch| ch.is_ascii_alphanumeric()) {
                    return None;
                }
                identifiers.push(piece.to_string());
            }
            identifiers
        };
        Some(Self {
            major,
            minor,
            patch,
            pre,
        })
    }

    /// The `major.minor.patch` triple a range shorthand anchors on.
    fn triple(&self) -> (u64, u64, u64) {
        (self.major, self.minor, self.patch)
    }
}

fn parse_number(raw: &str) -> Option<u64> {
    if raw.is_empty() || raw.len() > 9 || !raw.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    raw.parse().ok()
}

impl fmt::Display for Version {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}.{}.{}", self.major, self.minor, self.patch)?;
        if !self.pre.is_empty() {
            write!(formatter, "-{}", self.pre.join("."))?;
        }
        Ok(())
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        match self.triple().cmp(&other.triple()) {
            Ordering::Equal => {}
            ordering => return ordering,
        }
        // A pre-release sorts before the release it precedes; two pre-releases
        // compare identifier by identifier, numerically when both are numbers.
        match (self.pre.is_empty(), other.pre.is_empty()) {
            (true, true) => Ordering::Equal,
            (true, false) => Ordering::Greater,
            (false, true) => Ordering::Less,
            (false, false) => {
                for (left, right) in self.pre.iter().zip(other.pre.iter()) {
                    let ordering = match (left.parse::<u64>(), right.parse::<u64>()) {
                        (Ok(a), Ok(b)) => a.cmp(&b),
                        _ => left.cmp(right),
                    };
                    if ordering != Ordering::Equal {
                        return ordering;
                    }
                }
                self.pre.len().cmp(&other.pre.len())
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Operator {
    Eq,
    Gt,
    Ge,
    Lt,
    Le,
}

impl Operator {
    fn matches(self, ordering: std::cmp::Ordering) -> bool {
        use std::cmp::Ordering;
        match self {
            Operator::Eq => ordering == Ordering::Equal,
            Operator::Gt => ordering == Ordering::Greater,
            Operator::Ge => ordering != Ordering::Less,
            Operator::Lt => ordering == Ordering::Less,
            Operator::Le => ordering != Ordering::Greater,
        }
    }
}

/// A range: every comparator must hold. An empty range accepts everything.
#[derive(Debug, Clone, Default)]
pub struct Range {
    comparators: Vec<(Operator, Version)>,
}

impl Range {
    /// Parse a range such as `>=1.0.0 <2.0.0`, `^1.2.0`, `~1.2`, or `1.2.3`.
    pub fn parse(raw: &str) -> Option<Self> {
        let raw = raw.trim();
        if raw.is_empty() {
            return None;
        }
        if raw == "*" {
            return Some(Self::default());
        }
        let mut comparators = Vec::new();
        for token in raw.split_whitespace() {
            if token.len() > 80 {
                return None;
            }
            let (operator, rest) = if let Some(rest) = token.strip_prefix(">=") {
                (Operator::Ge, rest)
            } else if let Some(rest) = token.strip_prefix("<=") {
                (Operator::Le, rest)
            } else if let Some(rest) = token.strip_prefix('>') {
                (Operator::Gt, rest)
            } else if let Some(rest) = token.strip_prefix('<') {
                (Operator::Lt, rest)
            } else if let Some(rest) = token.strip_prefix('=') {
                (Operator::Eq, rest)
            } else if let Some(rest) = token.strip_prefix('^') {
                let base = Version::parse(rest)?;
                // `^1.2.3` means `>=1.2.3 <2.0.0`; `^0.2.3` means `>=0.2.3 <0.3.0`.
                let upper = if base.major > 0 {
                    Version {
                        major: base.major + 1,
                        minor: 0,
                        patch: 0,
                        pre: Vec::new(),
                    }
                } else if base.minor > 0 {
                    Version {
                        major: 0,
                        minor: base.minor + 1,
                        patch: 0,
                        pre: Vec::new(),
                    }
                } else {
                    Version {
                        major: 0,
                        minor: 0,
                        patch: base.patch + 1,
                        pre: Vec::new(),
                    }
                };
                comparators.push((Operator::Ge, base));
                comparators.push((Operator::Lt, upper));
                continue;
            } else if let Some(rest) = token.strip_prefix('~') {
                let base = Version::parse(rest)?;
                comparators.push((Operator::Ge, base.clone()));
                comparators.push((
                    Operator::Lt,
                    Version {
                        major: base.major,
                        minor: base.minor + 1,
                        patch: 0,
                        pre: Vec::new(),
                    },
                ));
                continue;
            } else {
                (Operator::Eq, token)
            };
            let version = Version::parse(rest)?;
            comparators.push((operator, version));
        }
        if comparators.is_empty() {
            return None;
        }
        Some(Self { comparators })
    }

    pub fn matches(&self, version: &Version) -> bool {
        self.comparators
            .iter()
            .all(|(operator, bound)| operator.matches(version.cmp(bound)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn version(raw: &str) -> Version {
        Version::parse(raw).unwrap_or_else(|| panic!("{raw} should parse"))
    }

    #[test]
    fn orders_releases_and_prereleases() {
        assert!(version("1.0.0") < version("1.0.1"));
        assert!(version("1.9.9") < version("1.10.0"));
        assert!(version("2.0.0") > version("1.99.99"));
        assert!(version("1.0.0-rc.2") < version("1.0.0"));
        assert!(version("1.0.0-rc.2") < version("1.0.0-rc.10"));
    }

    #[test]
    fn rejects_versions_it_does_not_understand() {
        for raw in ["", "1", "1.2", "1.2.3.4", "v1.2.3", "1.2.x", "1.2.3+build"] {
            assert!(Version::parse(raw).is_none(), "{raw} must be refused");
        }
    }

    #[test]
    fn checks_comparator_ranges() {
        let range = Range::parse(">=1.0.0 <2.0.0").unwrap();
        assert!(range.matches(&version("1.0.0")));
        assert!(range.matches(&version("1.9.9")));
        assert!(!range.matches(&version("2.0.0")));
        assert!(!range.matches(&version("0.9.9")));
    }

    #[test]
    fn checks_caret_and_tilde() {
        let caret = Range::parse("^1.2.3").unwrap();
        assert!(caret.matches(&version("1.2.3")));
        assert!(caret.matches(&version("1.9.0")));
        assert!(!caret.matches(&version("2.0.0")));

        let zero = Range::parse("^0.2.3").unwrap();
        assert!(zero.matches(&version("0.2.9")));
        assert!(!zero.matches(&version("0.3.0")));

        let tilde = Range::parse("~1.2.3").unwrap();
        assert!(tilde.matches(&version("1.2.9")));
        assert!(!tilde.matches(&version("1.3.0")));
    }

    #[test]
    fn accepts_an_exact_version_and_star() {
        assert!(Range::parse("=1.0.0").unwrap().matches(&version("1.0.0")));
        assert!(Range::parse("1.0.0").unwrap().matches(&version("1.0.0")));
        assert!(!Range::parse("1.0.0").unwrap().matches(&version("1.0.1")));
        assert!(Range::parse("*").unwrap().matches(&version("9.9.9")));
    }

    #[test]
    fn rejects_garbage_ranges() {
        for raw in ["", ">=", "^", ">=", "abc", ">=1.0.0 <"] {
            assert!(Range::parse(raw).is_none(), "{raw} must be refused");
        }
    }
}
