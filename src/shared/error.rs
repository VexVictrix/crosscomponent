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
        }
    }
}

impl std::error::Error for Error {}
