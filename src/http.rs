//! HTTP on ureq 3, with the small surface the tool uses: headers and a
//! timeout per request, and an error that carries the HTTP status and the
//! response headers (rate-limit waits read `Retry-After` and
//! `x-ratelimit-*` from 403/429 answers).
//!
//! One shared agent keeps connections open. It is configured so that
//! 4xx/5xx answers come back as responses; [`Request::call`] turns them into
//! [`Error::Status`] itself, keeping the headers.

use std::io::Read;
use std::sync::OnceLock;
use std::time::Duration;

/// Bodies read into memory are capped (feeds, API answers).
const BODY_LIMIT: u64 = 64 * 1024 * 1024;

fn agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| {
        ureq::Agent::config_builder()
            .http_status_as_error(false)
            .build()
            .into()
    })
}

#[derive(Clone, Copy)]
enum Method {
    Get,
    Head,
    Post,
    Patch,
}

/// A request being built.
pub struct Request {
    method: Method,
    url: String,
    headers: Vec<(String, String)>,
    timeout: Option<Duration>,
    response_timeout: Option<Duration>,
    follow_redirects: bool,
}

pub fn get(url: &str) -> Request {
    Request::new(Method::Get, url)
}

pub fn head(url: &str) -> Request {
    Request::new(Method::Head, url)
}

pub fn post(url: &str) -> Request {
    Request::new(Method::Post, url)
}

pub fn patch(url: &str) -> Request {
    Request::new(Method::Patch, url)
}

impl Request {
    fn new(method: Method, url: &str) -> Self {
        Request {
            method,
            url: url.to_string(),
            headers: Vec::new(),
            timeout: None,
            response_timeout: None,
            follow_redirects: true,
        }
    }

    /// Set a header.
    pub fn set(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.to_string(), value.to_string()));
        self
    }

    /// Limit for the whole request, body included.
    pub fn timeout(mut self, limit: Duration) -> Self {
        self.timeout = Some(limit);
        self
    }

    /// Return a 3xx answer as it is (read `location`) instead of following it.
    pub fn no_redirects(mut self) -> Self {
        self.follow_redirects = false;
        self
    }

    /// Limit for the server to start answering (headers).
    pub fn timeout_response(mut self, limit: Duration) -> Self {
        self.response_timeout = Some(limit);
        self
    }

    pub fn call(self) -> Result<Response, Error> {
        self.send(None)
    }

    pub fn send_json(self, value: serde_json::Value) -> Result<Response, Error> {
        self.send(Some(value.to_string()))
    }

    fn send(self, body: Option<String>) -> Result<Response, Error> {
        let result = match self.method {
            Method::Get | Method::Head => {
                let mut builder = match self.method {
                    Method::Head => agent().head(&self.url),
                    _ => agent().get(&self.url),
                };
                for (name, value) in &self.headers {
                    builder = builder.header(name, value);
                }
                builder
                    .config()
                    .timeout_global(self.timeout)
                    .timeout_recv_response(self.response_timeout)
                    .max_redirects(if self.follow_redirects { 10 } else { 0 })
                    .build()
                    .call()
            }
            Method::Post | Method::Patch => {
                let mut builder = match self.method {
                    Method::Patch => agent().patch(&self.url),
                    _ => agent().post(&self.url),
                }
                .header("Content-Type", "application/json");
                for (name, value) in &self.headers {
                    builder = builder.header(name, value);
                }
                builder
                    .config()
                    .timeout_global(self.timeout)
                    .timeout_recv_response(self.response_timeout)
                    .max_redirects(if self.follow_redirects { 10 } else { 0 })
                    .build()
                    .send(body.unwrap_or_default())
            }
        };
        let response = result.map_err(Error::Transport)?;
        let (parts, body) = response.into_parts();
        let status = parts.status.as_u16();
        let head = Head { status, headers: parts.headers };
        if status >= 400 {
            return Err(Error::Status(status, head));
        }
        Ok(Response { head, body })
    }
}

/// Status and headers of an answer.
#[derive(Debug)]
pub struct Head {
    status: u16,
    headers: ureq::http::HeaderMap,
}

impl Head {
    /// A header as text (case-insensitive name).
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|value| value.to_str().ok())
    }
}

/// A successful answer (status below 400).
pub struct Response {
    head: Head,
    body: ureq::Body,
}

impl Response {
    pub fn status(&self) -> u16 {
        self.head.status
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.head.header(name)
    }

    pub fn into_string(mut self) -> std::io::Result<String> {
        self.body
            .with_config()
            .limit(BODY_LIMIT)
            .read_to_string()
            .map_err(std::io::Error::other)
    }

    /// The body as text; bytes that are not UTF-8 (pages in Windows-1251,
    /// Latin-1, ...) become replacement characters instead of an error.
    pub fn into_text_lossy(mut self) -> std::io::Result<String> {
        let bytes = self
            .body
            .with_config()
            .limit(BODY_LIMIT)
            .read_to_vec()
            .map_err(std::io::Error::other)?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    pub fn into_json<T: serde::de::DeserializeOwned>(self) -> std::io::Result<T> {
        let text = self.into_string()?;
        serde_json::from_str(&text).map_err(std::io::Error::other)
    }

    /// The body as a stream (no size limit; for large downloads).
    pub fn into_reader(self) -> impl Read + Send + 'static {
        self.body.into_reader()
    }
}

#[derive(Debug)]
pub enum Error {
    /// The server answered with this status (4xx/5xx).
    Status(u16, Head),
    /// No answer: DNS, connection, TLS, timeout.
    Transport(ureq::Error),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Status(code, _) => write!(f, "HTTP status {code}"),
            Error::Transport(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for Error {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore]
    fn live_status_headers_and_body() {
        let ok = get("https://api.github.com/zen").set("User-Agent", "pkgscout-test").timeout(Duration::from_secs(30)).call().unwrap();
        assert_eq!(ok.status(), 200);
        assert!(!ok.into_string().unwrap().is_empty());
        match get("https://github.com/cli/cli/releases/tag/no-such-tag-xyz").timeout(Duration::from_secs(30)).call() {
            Err(Error::Status(404, head)) => assert_eq!(head.status, 404),
            other => panic!("expected 404, got {:?}", other.map(|r| r.status())),
        }
        let head = head("https://github.com/cli/cli/releases/download/v2.40.0/gh_2.40.0_windows_amd64.msi")
            .timeout(Duration::from_secs(30))
            .call()
            .unwrap();
        assert!(head.header("content-length").is_some());
    }
}
