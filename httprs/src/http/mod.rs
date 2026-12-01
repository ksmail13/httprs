use std::{
    collections::HashMap,
    fmt::{Display, Formatter},
    net::SocketAddr,
};

pub use ::http::{Uri, Version};

pub mod handler;
pub mod http1;

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub enum Error {
    ParseFail(String),
    ReadFail(String),
    WriteFail(String),
    BadRequest(SocketAddr, &'static str),
}

impl Display for Error {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::ParseFail(m) => write!(f, "HttpError: [parse fail] {}", m),
            Error::ReadFail(m) => write!(f, "HttpError: [read fail] {}", m),
            Error::WriteFail(m) => write!(f, "HttpError: [write fail] {}", m),
            Error::BadRequest(remote, msg) => {
                write!(f, "HttpError: [bad request] {} {}", remote, msg)
            }
        }
    }
}

impl std::error::Error for Error {}

pub fn parse_query(query: Option<&str>) -> HashMap<&str, Vec<&str>> {
    let mut map: HashMap<&str, Vec<&str>> = HashMap::new();
    let Some(query) = query else {
        return map;
    };

    for s in query.split('&').filter(|p| !p.is_empty()) {
        let (key, val) = match s.find('=') {
            Some(idx) => (&s[..idx], &s[idx + 1..]),
            None => (s, "true"),
        };
        map.entry(key).or_default().push(val);
    }

    map
}

fn version_str(version: Version) -> &'static str {
    match version {
        Version::HTTP_09 => "HTTP/0.9",
        Version::HTTP_10 => "HTTP/1.0",
        Version::HTTP_11 => "HTTP/1.1",
        Version::HTTP_2 => "HTTP/2.0",
        Version::HTTP_3 => "HTTP/3.0",
        _ => "HTTP/1.1",
    }
}

fn parse_version(s: &str) -> Option<Version> {
    if s.eq_ignore_ascii_case("http/1.0") {
        Some(Version::HTTP_10)
    } else if s.eq_ignore_ascii_case("http/1.1") {
        Some(Version::HTTP_11)
    } else {
        None
    }
}

#[cfg(test)]
mod test {
    use crate::http::{Uri, parse_query};

    #[test]
    fn test_parse_url() {
        let uri: Uri = "/test?asdf=asdf&asdf=fdsa".parse().unwrap();
        let param = parse_query(uri.query());

        assert_eq!(uri.path(), "/test");
        assert_eq!(param.get("asdf"), Some(&vec!["asdf", "fdsa"]));
    }

    #[test]
    fn test_no_param() {
        let uri: Uri = "/test".parse().unwrap();
        let param = parse_query(uri.query());

        assert_eq!(uri.path(), "/test");
        assert!(param.is_empty());
    }
}
