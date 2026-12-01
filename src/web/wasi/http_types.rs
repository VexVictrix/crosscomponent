//! `wasi:http/types` value types shared by the browser host. Their
//! `ComponentType` layouts are target-independent (and unit-tested
//! natively); the `Lower`/`Lift` impls live in `http.rs`.

use crate::shared::abi::ValType;
use crate::shared::typed::ComponentType;

/// `wasi:http/types.method`
#[derive(Clone, Debug, PartialEq)]
pub enum Method {
    Get,
    Head,
    Post,
    Put,
    Delete,
    Connect,
    Options,
    Trace,
    Patch,
    Other(String),
}

impl ComponentType for Method {
    fn ty() -> ValType {
        let mut cases = vec![None; 9];
        cases.push(Some(ValType::String));
        ValType::Variant(cases)
    }
    const SIZE: u32 = 12;
    const ALIGN: u32 = 4;
}

/// `wasi:http/types.scheme`
#[derive(Clone, Debug, PartialEq)]
pub enum Scheme {
    Http,
    Https,
    Other(String),
}

impl ComponentType for Scheme {
    fn ty() -> ValType {
        ValType::Variant(vec![None, None, Some(ValType::String)])
    }
    const SIZE: u32 = 12;
    const ALIGN: u32 = 4;
}

/// The `wasi:http/types.error-code` cases this host produces. The type
/// itself is the full WIT variant, so the import type check passes.
#[derive(Clone, Debug, PartialEq)]
pub enum ErrorCode {
    ConnectionTimeout,
    HttpRequestDenied,
    HttpRequestUriInvalid,
    InternalError(Option<String>),
}

impl ErrorCode {
    pub(crate) fn discriminant(&self) -> u8 {
        match self {
            ErrorCode::ConnectionTimeout => 8,
            ErrorCode::HttpRequestDenied => 15,
            ErrorCode::HttpRequestUriInvalid => 19,
            ErrorCode::InternalError(_) => 38,
        }
    }

    pub(crate) fn internal(msg: impl Into<String>) -> Self {
        ErrorCode::InternalError(Some(msg.into()))
    }
}

impl ComponentType for ErrorCode {
    fn ty() -> ValType {
        use ValType as V;
        let opt = |t: V| Some(V::Option(Box::new(t)));
        let dns = V::Record(vec![V::Option(Box::new(V::String)), V::Option(Box::new(V::U16))]);
        let tls = V::Record(vec![V::Option(Box::new(V::U8)), V::Option(Box::new(V::String))]);
        let field_size =
            V::Record(vec![V::Option(Box::new(V::String)), V::Option(Box::new(V::U32))]);
        V::Variant(vec![
            None,                        // DNS-timeout
            Some(dns),                   // DNS-error
            None,                        // destination-not-found
            None,                        // destination-unavailable
            None,                        // destination-IP-prohibited
            None,                        // destination-IP-unroutable
            None,                        // connection-refused
            None,                        // connection-terminated
            None,                        // connection-timeout
            None,                        // connection-read-timeout
            None,                        // connection-write-timeout
            None,                        // connection-limit-reached
            None,                        // TLS-protocol-error
            None,                        // TLS-certificate-error
            Some(tls),                   // TLS-alert-received
            None,                        // HTTP-request-denied
            None,                        // HTTP-request-length-required
            opt(V::U64),                 // HTTP-request-body-size
            None,                        // HTTP-request-method-invalid
            None,                        // HTTP-request-URI-invalid
            None,                        // HTTP-request-URI-too-long
            opt(V::U32),                 // HTTP-request-header-section-size
            opt(field_size.clone()),     // HTTP-request-header-size
            opt(V::U32),                 // HTTP-request-trailer-section-size
            Some(field_size.clone()),    // HTTP-request-trailer-size
            None,                        // HTTP-response-incomplete
            opt(V::U32),                 // HTTP-response-header-section-size
            Some(field_size.clone()),    // HTTP-response-header-size
            opt(V::U64),                 // HTTP-response-body-size
            opt(V::U32),                 // HTTP-response-trailer-section-size
            Some(field_size),            // HTTP-response-trailer-size
            opt(V::String),              // HTTP-response-transfer-coding
            opt(V::String),              // HTTP-response-content-coding
            None,                        // HTTP-response-timeout
            None,                        // HTTP-upgrade-failed
            None,                        // HTTP-protocol-error
            None,                        // loop-detected
            None,                        // configuration-error
            opt(V::String),              // internal-error
        ])
    }
    const SIZE: u32 = 32;
    const ALIGN: u32 = 8;
}

/// Payload offset of `error-code` (its largest payload alignment is 8).
pub(crate) const ERROR_CODE_PAYLOAD: usize = 8;

/// `wasi:http/types.header-error`
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum HeaderError {
    InvalidSyntax,
    Forbidden,
    Immutable,
}

impl ComponentType for HeaderError {
    fn ty() -> ValType {
        ValType::Variant(vec![None, None, None])
    }
    const SIZE: u32 = 1;
    const ALIGN: u32 = 1;
}

/// Request headers fetch won't send (see the Fetch spec's forbidden request
/// headers), rejected up front instead of being dropped silently.
const FORBIDDEN: &[&str] = &[
    "accept-charset",
    "accept-encoding",
    "access-control-request-headers",
    "access-control-request-method",
    "connection",
    "content-length",
    "cookie",
    "date",
    "dnt",
    "expect",
    "host",
    "keep-alive",
    "origin",
    "referer",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
    "via",
];

pub(crate) fn check_name(name: &str) -> std::result::Result<String, HeaderError> {
    let token = |c: char| c.is_ascii_alphanumeric() || "!#$%&'*+-.^_`|~".contains(c);
    if name.is_empty() || !name.chars().all(token) {
        return Err(HeaderError::InvalidSyntax);
    }
    let lower = name.to_ascii_lowercase();
    if FORBIDDEN.contains(&lower.as_str())
        || lower.starts_with("proxy-")
        || lower.starts_with("sec-")
    {
        return Err(HeaderError::Forbidden);
    }
    Ok(lower)
}

pub(crate) fn check_value(v: &[u8]) -> std::result::Result<(), HeaderError> {
    if v.iter().any(|&b| b == b'\r' || b == b'\n' || b == 0) {
        Err(HeaderError::InvalidSyntax)
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layouts_match_the_wit_types() {
        for (ty, size, align) in [
            (ErrorCode::ty(), ErrorCode::SIZE, ErrorCode::ALIGN),
            (Method::ty(), Method::SIZE, Method::ALIGN),
            (Scheme::ty(), Scheme::SIZE, Scheme::ALIGN),
            (HeaderError::ty(), HeaderError::SIZE, HeaderError::ALIGN),
        ] {
            assert_eq!((ty.size(), ty.alignment()), (size, align), "{ty:?}");
        }
        let ValType::Variant(cases) = ErrorCode::ty() else { unreachable!() };
        assert_eq!(cases.len(), 39);
        assert_eq!(
            crate::shared::abi::variant_payload_offset(&cases) as usize,
            ERROR_CODE_PAYLOAD
        );
    }

    #[test]
    fn header_names() {
        assert_eq!(check_name("Content-Type"), Ok("content-type".into()));
        assert_eq!(check_name("bad name"), Err(HeaderError::InvalidSyntax));
        assert_eq!(check_name("Host"), Err(HeaderError::Forbidden));
        assert_eq!(check_name("Sec-Fetch-Mode"), Err(HeaderError::Forbidden));
        assert_eq!(check_value(b"a\r\nb"), Err(HeaderError::InvalidSyntax));
    }
}
