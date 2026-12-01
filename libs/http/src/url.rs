//! URLs (the subset HTTP clients need): `scheme://[user@]host[:port][/path][?query][#frag]`.

use alloc::format;
use alloc::string::{String, ToString};
use core::fmt;

/// Longest URL accepted.
pub const MAX_LEN: usize = 8192;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scheme {
    Http,
    Https,
}

impl Scheme {
    pub fn default_port(self) -> u16 {
        match self {
            Scheme::Http => 80,
            Scheme::Https => 443,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Scheme::Http => "http",
            Scheme::Https => "https",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UrlError {
    Empty,
    TooLong,
    /// Not `http` or `https`.
    UnsupportedScheme,
    BadHost,
    BadPort,
    /// IPv6 literal (`[::1]`): not supported yet.
    Ipv6,
}

impl fmt::Display for UrlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            UrlError::Empty => "empty URL",
            UrlError::TooLong => "URL too long",
            UrlError::UnsupportedScheme => "unsupported scheme (only http:// and https://)",
            UrlError::BadHost => "bad host name",
            UrlError::BadPort => "bad port",
            UrlError::Ipv6 => "IPv6 addresses are not supported",
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Url {
    pub scheme: Scheme,
    /// Lower-case host name or dotted IPv4 address.
    pub host: String,
    pub port: u16,
    /// Path and query, always starting with `/`.
    pub path: String,
}

fn valid_host(h: &str) -> bool {
    !h.is_empty()
        && h.len() <= 253
        && h.split('.').all(|l| {
            !l.is_empty()
                && l.len() <= 63
                && l.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        })
}

impl Url {
    /// Parses an absolute URL. A missing scheme means `http://` (like curl).
    pub fn parse(s: &str) -> Result<Url, UrlError> {
        let s = s.trim();
        if s.is_empty() {
            return Err(UrlError::Empty);
        }
        if s.len() > MAX_LEN {
            return Err(UrlError::TooLong);
        }
        let (scheme, rest) = match s.find("://") {
            Some(i) => {
                let sc = &s[..i];
                let scheme = if sc.eq_ignore_ascii_case("http") {
                    Scheme::Http
                } else if sc.eq_ignore_ascii_case("https") {
                    Scheme::Https
                } else {
                    return Err(UrlError::UnsupportedScheme);
                };
                (scheme, &s[i + 3..])
            }
            None => (Scheme::Http, s),
        };
        // Authority ends at the first '/', '?' or '#'.
        let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let (auth, tail) = rest.split_at(end);
        let auth = match auth.rfind('@') {
            Some(i) => &auth[i + 1..],
            None => auth,
        };
        if auth.starts_with('[') {
            return Err(UrlError::Ipv6);
        }
        let (host, port) = match auth.rsplit_once(':') {
            Some((h, p)) => {
                if p.is_empty() {
                    (h, scheme.default_port())
                } else {
                    if !p.bytes().all(|b| b.is_ascii_digit()) || p.len() > 5 {
                        return Err(UrlError::BadPort);
                    }
                    let v: u32 = p.parse().map_err(|_| UrlError::BadPort)?;
                    if v == 0 || v > 65535 {
                        return Err(UrlError::BadPort);
                    }
                    (h, v as u16)
                }
            }
            None => (auth, scheme.default_port()),
        };
        let host = host.trim_end_matches('.').to_ascii_lowercase();
        if !valid_host(&host) {
            return Err(UrlError::BadHost);
        }
        let tail = tail.split('#').next().unwrap_or("");
        let path = if tail.is_empty() {
            String::from("/")
        } else if tail.starts_with('?') {
            format!("/{tail}")
        } else {
            tail.to_string()
        };
        Ok(Url {
            scheme,
            host,
            port,
            path,
        })
    }

    /// The `Host:` header value (port only when not the default).
    pub fn host_header(&self) -> String {
        if self.port == self.scheme.default_port() {
            self.host.clone()
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }

    /// Resolves a `Location:` value against this URL (absolute, scheme-relative,
    /// absolute-path or relative-path references, RFC 3986 5.2 lite).
    pub fn join(&self, loc: &str) -> Result<Url, UrlError> {
        let loc = loc.trim();
        if loc.is_empty() {
            return Ok(self.clone());
        }
        if loc.len() > MAX_LEN {
            return Err(UrlError::TooLong);
        }
        if let Some(i) = loc.find("://")
            && !loc[..i].contains(['/', '?', '#'])
        {
            return Url::parse(loc);
        }
        if let Some(rest) = loc.strip_prefix("//") {
            return Url::parse(&format!("{}://{}", self.scheme.as_str(), rest));
        }
        let path = if loc.starts_with('/') {
            String::from(loc)
        } else if loc.starts_with('?') {
            let base = self.path.split('?').next().unwrap_or("/");
            format!("{base}{loc}")
        } else {
            let base = self.path.split('?').next().unwrap_or("/");
            let dir = &base[..base.rfind('/').map_or(0, |i| i + 1)];
            format!("{dir}{loc}")
        };
        let path = normalize(path.split('#').next().unwrap_or("/"));
        Ok(Url {
            scheme: self.scheme,
            host: self.host.clone(),
            port: self.port,
            path,
        })
    }

    /// Last path segment (without the query), for saving to a file; `None` for a
    /// directory-like path.
    pub fn file_name(&self) -> Option<&str> {
        let p = self.path.split('?').next().unwrap_or("");
        let name = p.rsplit('/').next().unwrap_or("");
        (!name.is_empty() && name != "." && name != "..").then_some(name)
    }
}

/// Removes `.` and `..` segments.
fn normalize(path: &str) -> String {
    let (p, q) = match path.find('?') {
        Some(i) => (&path[..i], &path[i..]),
        None => (path, ""),
    };
    let mut out: alloc::vec::Vec<&str> = alloc::vec::Vec::new();
    let trailing = p.ends_with('/') || p.ends_with("/.") || p.ends_with("/..");
    for seg in p.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                out.pop();
            }
            s => out.push(s),
        }
    }
    let mut s = String::from("/");
    s.push_str(&out.join("/"));
    if trailing && !s.ends_with('/') {
        s.push('/');
    }
    s.push_str(q);
    s
}

impl fmt::Display for Url {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}://{}{}",
            self.scheme.as_str(),
            self.host_header(),
            self.path
        )
    }
}
