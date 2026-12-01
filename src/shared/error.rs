use std::fmt;

pub type Result<T, E = Error> = std::result::Result<T, E>;

#[derive(Debug)]
pub enum Error {
    /// The component binary failed validation or translation.
    InvalidComponent(String),
    /// No provider was found for an import.
    UnresolvedImport { name: String },
    /// A provider exists but its types don't match the import.
    TypeMismatch { name: String, detail: String },
    /// A name was defined twice in a linker.
    AlreadyDefined(String),
    /// The engine lacks a required wasm feature (e.g. multi-memory).
    UnsupportedEngine(&'static str),
    /// The guest trapped.
    Trap(String),
    /// Functionality planned but not built yet.
    Unimplemented(&'static str),
    /// A host function failed. The guest that called it trapped, and the
    /// call that entered the guest returns this error.
    Host(Box<dyn std::error::Error + Send + Sync>),
    /// The guest called `wasi:cli/exit` with this status (0 = success).
    Exit(i32),
}

impl Error {
    /// A host error with a message, for returning from host functions.
    pub fn msg(msg: impl fmt::Display) -> Self {
        Error::Host(msg.to_string().into())
    }

    /// A host error wrapping `e` (recover it with
    /// `if let Error::Host(e) = err { e.downcast::<E>() }`).
    pub fn host(e: impl std::error::Error + Send + Sync + 'static) -> Self {
        Error::Host(Box::new(e))
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::InvalidComponent(m) => write!(f, "invalid component: {m}"),
            Error::UnresolvedImport { name } => write!(f, "unresolved import `{name}`"),
            Error::TypeMismatch { name, detail } => {
                write!(f, "type mismatch for `{name}`: {detail}")
            }
            Error::AlreadyDefined(name) => write!(f, "`{name}` is already defined"),
            Error::UnsupportedEngine(feat) => {
                write!(f, "wasm engine does not support required feature: {feat}")
            }
            Error::Trap(m) => write!(f, "wasm trap: {m}"),
            Error::Unimplemented(what) => write!(f, "not implemented yet: {what}"),
            Error::Host(e) => write!(f, "host function failed: {e}"),
            Error::Exit(code) => write!(f, "guest exited with status {code}"),
        }
    }
}

impl std::error::Error for Error {}
