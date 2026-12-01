//! Stub WASI providers (`docs/DESIGN.md` §9). Real implementations are out of
//! scope; the goal is for typical `wasm32-wasip2` Rust guests to link and run.

/// What a stubbed interface does when called.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StubPolicy {
    /// Return an empty or default value (e.g. no args, no env).
    Empty,
    /// Forward to a browser API via web-sys (console, clocks, crypto).
    Browser,
    /// Return the interface's error variant (e.g. `unsupported`).
    ErrorResult,
    /// Trap, naming the interface and function.
    Trap,
}

/// The default stub table. Interfaces not listed here fall back to
/// [`StubPolicy::Trap`].
pub const DEFAULT_STUBS: &[(&str, StubPolicy)] = &[
    ("wasi:cli/environment", StubPolicy::Empty),
    ("wasi:cli/exit", StubPolicy::Trap),
    ("wasi:cli/stdin", StubPolicy::Empty),
    ("wasi:cli/stdout", StubPolicy::Browser),
    ("wasi:cli/stderr", StubPolicy::Browser),
    ("wasi:io/error", StubPolicy::Empty),
    ("wasi:io/streams", StubPolicy::Browser),
    ("wasi:io/poll", StubPolicy::Empty),
    ("wasi:clocks/monotonic-clock", StubPolicy::Browser),
    ("wasi:clocks/wall-clock", StubPolicy::Browser),
    ("wasi:random/random", StubPolicy::Browser),
    ("wasi:random/insecure", StubPolicy::Browser),
    ("wasi:random/insecure-seed", StubPolicy::Browser),
    ("wasi:filesystem/types", StubPolicy::ErrorResult),
    ("wasi:filesystem/preopens", StubPolicy::Empty),
    ("wasi:sockets/tcp", StubPolicy::ErrorResult),
    ("wasi:sockets/udp", StubPolicy::ErrorResult),
];

/// Look up the stub policy for an interface name, ignoring its version.
pub fn policy_for(interface: &str) -> StubPolicy {
    let base = interface.split('@').next().unwrap_or(interface);
    DEFAULT_STUBS
        .iter()
        .find(|(name, _)| *name == base)
        .map(|(_, p)| *p)
        .unwrap_or(StubPolicy::Trap)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versioned_lookup() {
        assert_eq!(policy_for("wasi:cli/stdout@0.2.3"), StubPolicy::Browser);
        assert_eq!(policy_for("wasi:http/types@0.2.0"), StubPolicy::Trap);
    }
}
