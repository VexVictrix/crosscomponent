//! WIT interface naming and the semver rules used for dynamic linking.

use std::fmt;

/// A parsed interface name: `namespace:package/interface@version`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct InterfaceName {
    pub namespace: String,
    pub package: String,
    pub interface: String,
    pub version: Option<Version>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Version {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
}

impl InterfaceName {
    /// Parses `ns:pkg/iface` or `ns:pkg/iface@1.2.3`. Pre-release and build
    /// suffixes are not supported yet.
    pub fn parse(s: &str) -> Option<Self> {
        let (path, version) = match s.split_once('@') {
            Some((p, v)) => (p, Some(Version::parse(v)?)),
            None => (s, None),
        };
        let (ns, rest) = path.split_once(':')?;
        let (pkg, iface) = rest.split_once('/')?;
        if ns.is_empty() || pkg.is_empty() || iface.is_empty() {
            return None;
        }
        Some(Self {
            namespace: ns.into(),
            package: pkg.into(),
            interface: iface.into(),
            version,
        })
    }

    /// Can a provider exporting `self` satisfy an import of `import`?
    ///
    /// Component-model rule: names must match exactly, and versions must be
    /// semver-compatible: same major (or same minor if major is 0, or same
    /// patch if both are 0), and the provider must be at least the import version.
    pub fn satisfies(&self, import: &InterfaceName) -> bool {
        if self.namespace != import.namespace
            || self.package != import.package
            || self.interface != import.interface
        {
            return false;
        }
        match (&self.version, &import.version) {
            (None, None) => true,
            (Some(p), Some(i)) => p.compatible_with(i),
            _ => false,
        }
    }
}

impl Version {
    pub fn parse(s: &str) -> Option<Self> {
        let mut it = s.split('.');
        let v = Self {
            major: it.next()?.parse().ok()?,
            minor: it.next()?.parse().ok()?,
            patch: it.next()?.parse().ok()?,
        };
        it.next().is_none().then_some(v)
    }

    /// Is `self` (provider) a valid substitute for `want` (import)?
    pub fn compatible_with(&self, want: &Version) -> bool {
        let same_track = match (want.major, want.minor) {
            (0, 0) => self.major == 0 && self.minor == 0 && self.patch == want.patch,
            (0, m) => self.major == 0 && self.minor == m,
            (m, _) => self.major == m,
        };
        same_track && self >= want
    }
}

impl fmt::Display for InterfaceName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}/{}", self.namespace, self.package, self.interface)?;
        if let Some(v) = &self.version {
            write!(f, "@{}.{}.{}", v.major, v.minor, v.patch)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn n(s: &str) -> InterfaceName {
        InterfaceName::parse(s).unwrap()
    }

    #[test]
    fn parse_roundtrip() {
        assert_eq!(n("my:math/ops@1.2.3").to_string(), "my:math/ops@1.2.3");
        assert_eq!(n("wasi:cli/stdout").to_string(), "wasi:cli/stdout");
        assert!(InterfaceName::parse("nope").is_none());
    }

    #[test]
    fn semver_matching() {
        assert!(n("a:b/c@1.4.0").satisfies(&n("a:b/c@1.2.0")));
        assert!(!n("a:b/c@1.1.0").satisfies(&n("a:b/c@1.2.0")));
        assert!(!n("a:b/c@2.0.0").satisfies(&n("a:b/c@1.2.0")));
        assert!(n("a:b/c@0.2.9").satisfies(&n("a:b/c@0.2.1")));
        assert!(!n("a:b/c@0.3.0").satisfies(&n("a:b/c@0.2.1")));
        assert!(!n("a:b/c@0.0.2").satisfies(&n("a:b/c@0.0.1")));
        assert!(!n("a:b/d@1.2.0").satisfies(&n("a:b/c@1.2.0")));
    }
}
