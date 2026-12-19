//! Synchronous HTTP facade backed by the shared `reqwest` + `tokio` stack.
//!
//! Keeps the small surface the pipeline uses: per-request headers, response
//! and overall timeouts, optional redirect suppression, streaming body reads,
//! and an [`Error`] that preserves HTTP status codes and response headers
//! (`Retry-After`, `x-ratelimit-*`) on 4xx/5xx answers.
//!
//! Requests run on a dedicated background Tokio runtime via channel handoff,
//! so callers work identically from plain threads, Rayon workers, or inside
//! another Tokio runtime without nested `block_on` panics.

use std::io::Read;
use std::sync::OnceLock;
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

/// Bodies read into memory are capped (feeds, API answers).
const BODY_LIMIT: u64 = 64 * 1024 * 1024;

fn runtime() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("pkgscout-http")
            .enable_all()
            .build()
            .expect("http runtime")
    })
}

/// Most redirects followed.
const MAX_REDIRECTS: usize = 10;

/// Whether an address is one a redirect from a public URL must not reach:
/// loopback, private (RFC 1918 and unique-local), link-local (the cloud
/// metadata address is in here), shared address space, unspecified and
/// broadcast.
pub fn is_internal_address(address: std::net::IpAddr) -> bool {
    use std::net::IpAddr;
    match address {
        IpAddr::V4(v4) => {
            let octets = v4.octets();
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                || v4.is_documentation()
                || octets[0] >= 240
                || (octets[0] == 100 && (64..128).contains(&octets[1]))
                || (octets[0] == 198 && (octets[1] & 0xfe) == 18)
                || (octets[0] == 192 && octets[1] == 0 && octets[2] == 0)
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_internal_address(IpAddr::V4(v4));
            }
            let first = v6.segments()[0];
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (first == 0x2001 && v6.segments()[1] == 0x0db8)
                || (first & 0xfe00) == 0xfc00
                || (first & 0xffc0) == 0xfe80
        }
    }
}

/// Whether a redirect target is an internal host: an internal IP address
/// or `localhost`. Host names that resolve to internal addresses are
/// stopped by [`PublicOnlyResolver`].
fn is_internal_target(url: &reqwest::Url) -> bool {
    match url.host() {
        Some(url::Host::Ipv4(v4)) => is_internal_address(std::net::IpAddr::V4(v4)),
        Some(url::Host::Ipv6(v6)) => is_internal_address(std::net::IpAddr::V6(v6)),
        Some(url::Host::Domain(name)) => {
            let name = name.trim_end_matches('.').to_ascii_lowercase();
            name == "localhost" || name.ends_with(".localhost")
        }
        None => true,
    }
}

/// Refuse a URL whose host is itself an internal IP address or `localhost`.
/// The DNS resolver never sees IP literals, so this covers the first request;
/// redirects are checked by [`safe_redirect_policy`].
pub fn ensure_public_url(url: &reqwest::Url) -> Result<(), String> {
    if is_internal_target(url) {
        Err(format!("refusing to connect to an internal address: {url}"))
    } else {
        Ok(())
    }
}

/// A client builder with the protections for fetching untrusted URLs:
/// internal DNS answers are dropped and redirects to internal hosts are
/// refused. Every `reqwest` client in the program starts from this.
pub fn hardened_builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .dns_resolver(public_only_resolver())
        .redirect(safe_redirect_policy())
}

/// A DNS resolver that drops internal addresses from every answer, so a host
/// name that points at loopback, the local network or a metadata service
/// cannot be reached, on the first request or after a redirect. When every
/// answer is internal the lookup fails.
#[derive(Debug, Default)]
pub struct PublicOnlyResolver;

impl reqwest::dns::Resolve for PublicOnlyResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        Box::pin(async move {
            let host = name.as_str().to_owned();
            let all = tokio::net::lookup_host((host.as_str(), 0)).await?;
            let public: Vec<std::net::SocketAddr> = all
                .filter(|address| !is_internal_address(address.ip()))
                .collect();
            if public.is_empty() {
                let error: Box<dyn std::error::Error + Send + Sync> =
                    format!("{host} resolves only to internal addresses").into();
                return Err(error);
            }
            let addresses: reqwest::dns::Addrs = Box::new(public.into_iter());
            Ok(addresses)
        })
    }
}

/// A resolver for a client builder: [`PublicOnlyResolver`] behind an `Arc`.
pub fn public_only_resolver() -> std::sync::Arc<PublicOnlyResolver> {
    std::sync::Arc::new(PublicOnlyResolver)
}

/// Follow up to ten redirects, but refuse one that leads to an internal
/// address (a runner's metadata service, localhost, the local network).
pub fn safe_redirect_policy() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= MAX_REDIRECTS {
            attempt.error("too many redirects")
        } else if is_internal_target(attempt.url()) {
            let message = format!("refusing to follow a redirect to {}", attempt.url());
            attempt.error(message)
        } else {
            attempt.follow()
        }
    })
}

fn client(follow_redirects: bool) -> &'static reqwest::Client {
    static FOLLOW: OnceLock<reqwest::Client> = OnceLock::new();
    static NO_FOLLOW: OnceLock<reqwest::Client> = OnceLock::new();
    if follow_redirects {
        FOLLOW.get_or_init(|| hardened_builder().build().expect("http client"))
    } else {
        NO_FOLLOW.get_or_init(|| {
            reqwest::Client::builder()
                .dns_resolver(public_only_resolver())
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .expect("http client (no redirects)")
        })
    }
}

fn wait_channel<T>(rx: Receiver<T>) -> Option<T> {
    if tokio::runtime::Handle::try_current().is_ok() {
        tokio::task::block_in_place(|| rx.recv().ok())
    } else {
        rx.recv().ok()
    }
}

#[derive(Clone, Copy)]
enum Method {
    Get,
    Head,
    Post,
    Patch,
}

thread_local! {
    static FAILURES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// How many requests made by this thread failed in a way that may pass
/// (no answer, timeout, 429, 5xx). Compare two readings to learn whether
/// a piece of work met such a failure; a 404 or other 4xx does not count.
pub fn temporary_failures_on_this_thread() -> u64 {
    FAILURES.with(std::cell::Cell::get)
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
        let (head_tx, head_rx) =
            mpsc::sync_channel::<Result<(Head, Receiver<std::io::Result<Vec<u8>>>), Error>>(1);
        runtime().handle().spawn(async move {
            let http_client = client(self.follow_redirects);
            if let Some(message) = reqwest::Url::parse(&self.url)
                .ok()
                .and_then(|url| ensure_public_url(&url).err())
            {
                let _ = head_tx.send(Err(Error::Message(message)));
                return;
            }
            let req_method = match self.method {
                Method::Get => reqwest::Method::GET,
                Method::Head => reqwest::Method::HEAD,
                Method::Post => reqwest::Method::POST,
                Method::Patch => reqwest::Method::PATCH,
            };
            let mut builder = http_client.request(req_method, &self.url);
            if matches!(self.method, Method::Post | Method::Patch) {
                builder = builder.header("Content-Type", "application/json");
            }
            for (name, value) in &self.headers {
                builder = builder.header(name.as_str(), value.as_str());
            }
            if let Some(limit) = self.timeout {
                builder = builder.timeout(limit);
            }
            if let Some(payload) = body {
                builder = builder.body(payload);
            }

            let send_fut = builder.send();
            let sent = match self.response_timeout {
                Some(resp_limit) => match tokio::time::timeout(resp_limit, send_fut).await {
                    Ok(res) => res.map_err(Error::from_reqwest),
                    Err(_) => Err(Error::Message(format!(
                        "response header timeout after {}s",
                        resp_limit.as_secs_f64()
                    ))),
                },
                None => send_fut.await.map_err(Error::from_reqwest),
            };

            let mut response = match sent {
                Ok(resp) => resp,
                Err(err) => {
                    let _ = head_tx.send(Err(err));
                    return;
                }
            };

            let status = response.status().as_u16();
            let headers = response.headers().clone();
            let head = Head { status, headers };
            if status >= 400 {
                let _ = head_tx.send(Err(Error::Status(status, head)));
                return;
            }

            let (body_tx, body_rx) = mpsc::sync_channel::<std::io::Result<Vec<u8>>>(4);
            if head_tx.send(Ok((head, body_rx))).is_err() {
                return;
            }

            loop {
                match response.chunk().await {
                    Ok(Some(chunk)) => {
                        if body_tx.send(Ok(chunk.to_vec())).is_err() {
                            break;
                        }
                    }
                    Ok(None) => break,
                    Err(err) => {
                        let _ = body_tx.send(Err(std::io::Error::other(err.to_string())));
                        break;
                    }
                }
            }
        });

        match wait_channel(head_rx) {
            Some(Ok((head, body_rx))) => Ok(Response { head, body_rx }),
            Some(Err(err)) => {
                if err.is_temporary() {
                    FAILURES.with(|count| count.set(count.get() + 1));
                }
                Err(err)
            }
            None => {
                FAILURES.with(|count| count.set(count.get() + 1));
                Err(Error::Message(
                    "HTTP worker channel closed unexpectedly".into(),
                ))
            }
        }
    }
}

/// Status and headers of an answer.
#[derive(Debug)]
pub struct Head {
    status: u16,
    headers: reqwest::header::HeaderMap,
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
    body_rx: Receiver<std::io::Result<Vec<u8>>>,
}

struct ChannelReader {
    rx: Receiver<std::io::Result<Vec<u8>>>,
    current: Vec<u8>,
    offset: usize,
}

impl Read for ChannelReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        while self.offset >= self.current.len() {
            let next = if tokio::runtime::Handle::try_current().is_ok() {
                tokio::task::block_in_place(|| self.rx.recv())
            } else {
                self.rx.recv()
            };
            match next {
                Ok(Ok(chunk)) => {
                    self.current = chunk;
                    self.offset = 0;
                }
                Ok(Err(err)) => return Err(err),
                Err(_) => return Ok(0),
            }
        }
        let available = &self.current[self.offset..];
        let to_copy = available.len().min(buf.len());
        buf[..to_copy].copy_from_slice(&available[..to_copy]);
        self.offset += to_copy;
        Ok(to_copy)
    }
}

impl Response {
    pub fn status(&self) -> u16 {
        self.head.status
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.head.header(name)
    }

    fn read_limited_bytes(self) -> std::io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        let mut limited = self.into_reader().take(BODY_LIMIT + 1);
        limited.read_to_end(&mut bytes)?;
        if bytes.len() as u64 > BODY_LIMIT {
            return Err(std::io::Error::other(format!(
                "HTTP response body exceeds {BODY_LIMIT} bytes"
            )));
        }
        Ok(bytes)
    }

    pub fn into_string(self) -> std::io::Result<String> {
        let bytes = self.read_limited_bytes()?;
        String::from_utf8(bytes).map_err(std::io::Error::other)
    }

    /// The body as text; bytes that are not UTF-8 (pages in Windows-1251,
    /// Latin-1, ...) become replacement characters instead of an error.
    pub fn into_text_lossy(self) -> std::io::Result<String> {
        let bytes = self.read_limited_bytes()?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    pub fn into_json<T: serde::de::DeserializeOwned>(self) -> std::io::Result<T> {
        let text = self.into_string()?;
        serde_json::from_str(&text).map_err(std::io::Error::other)
    }

    /// The body as a stream (no size limit; for large downloads).
    pub fn into_reader(self) -> impl Read + Send + 'static {
        ChannelReader {
            rx: self.body_rx,
            current: Vec::new(),
            offset: 0,
        }
    }
}

impl Error {
    /// A failure that may pass on a later try: no answer, a timeout,
    /// 429 or a 5xx. Not a 404 or another 4xx.
    pub fn is_temporary(&self) -> bool {
        match self {
            Error::Status(code, _) => *code == 429 || *code >= 500,
            _ => true,
        }
    }
}

#[derive(Debug)]
pub enum Error {
    /// The server answered with this status (4xx/5xx).
    Status(u16, Head),
    /// No answer: DNS, connection, TLS, timeout.
    Transport {
        message: String,
        host_not_found: bool,
    },
    /// Local timeout or channel error.
    Message(String),
}

impl Error {
    fn from_reqwest(error: reqwest::Error) -> Self {
        let mut chain = error.to_string();
        let mut cur = std::error::Error::source(&error);
        while let Some(src) = cur {
            chain.push_str(": ");
            chain.push_str(&src.to_string());
            cur = src.source();
        }
        let host_not_found = is_nxdomain_message(&chain);
        Self::Transport {
            message: chain,
            host_not_found,
        }
    }

    /// True when DNS reported a non-existent domain (rather than a transient timeout).
    pub fn is_host_not_found(&self) -> bool {
        matches!(
            self,
            Self::Transport {
                host_not_found: true,
                ..
            }
        )
    }
}

fn is_nxdomain_message(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    if lower.contains("temporary failure in name resolution") || lower.contains("try again") {
        return false;
    }
    const MARKERS: [&str; 4] = [
        "nodename nor servname provided",
        "name or service not known",
        "no such host is known",
        "no record found",
    ];
    MARKERS.iter().any(|marker| lower.contains(marker))
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Status(code, _) => write!(f, "HTTP status {code}"),
            Error::Transport { message, .. } | Error::Message(message) => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for Error {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_definite_dns_nxdomain_messages() {
        assert!(is_nxdomain_message(
            "dns error: failed to lookup address information: nodename nor servname provided, or not known"
        ));
        assert!(is_nxdomain_message("dns error: Name or service not known"));
        assert!(is_nxdomain_message(
            "dns error: No such host is known. (os error 11001)"
        ));
        assert!(!is_nxdomain_message(
            "dns error: Temporary failure in name resolution"
        ));
        assert!(!is_nxdomain_message("connection timed out"));
    }

    #[test]
    #[ignore]
    fn live_status_headers_and_body() {
        let ok = get("https://api.github.com/zen")
            .set("User-Agent", "pkgscout-test")
            .timeout(Duration::from_secs(30))
            .call()
            .unwrap();
        assert_eq!(ok.status(), 200);
        assert!(!ok.into_string().unwrap().is_empty());
        match get("https://github.com/cli/cli/releases/tag/no-such-tag-xyz")
            .timeout(Duration::from_secs(30))
            .call()
        {
            Err(Error::Status(404, head)) => assert_eq!(head.status, 404),
            other => panic!("expected 404, got {:?}", other.map(|r| r.status())),
        }
        let head = head(
            "https://github.com/cli/cli/releases/download/v2.40.0/gh_2.40.0_windows_amd64.msi",
        )
        .timeout(Duration::from_secs(30))
        .call()
        .unwrap();
        assert!(head.header("content-length").is_some());
    }

    #[test]
    fn internal_addresses_are_recognised() {
        for text in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "::1",
            "fe80::1",
            "fd00::1",
            "::ffff:127.0.0.1",
        ] {
            let address: std::net::IpAddr = text.parse().unwrap();
            assert!(is_internal_address(address), "{text}");
        }
        for text in [
            "8.8.8.8",
            "140.82.112.3",
            "172.32.0.1",
            "100.128.0.1",
            "2606:4700::1111",
        ] {
            let address: std::net::IpAddr = text.parse().unwrap();
            assert!(!is_internal_address(address), "{text}");
        }
    }

    #[test]
    fn redirect_targets_are_checked_by_host() {
        let check = |text: &str| is_internal_target(&reqwest::Url::parse(text).unwrap());
        assert!(check("http://169.254.169.254/latest/meta-data/"));
        assert!(check("http://localhost:8080/x"));
        assert!(check("http://[::1]/x"));
        assert!(!check("https://github.com/a/b"));
        assert!(!check("https://objects.githubusercontent.com/x"));
    }

    #[tokio::test]
    async fn resolver_refuses_names_that_resolve_only_to_internal_addresses() {
        use reqwest::dns::Resolve;
        let name: reqwest::dns::Name = "localhost".parse().expect("name");
        let result = PublicOnlyResolver.resolve(name).await;
        assert!(result.is_err(), "localhost must be refused");
    }

    #[test]
    fn new_ranges_are_internal() {
        for text in [
            "224.0.0.1",
            "239.255.255.250",
            "198.18.0.1",
            "198.19.255.255",
            "192.0.0.8",
            "192.0.2.1",
            "198.51.100.7",
            "203.0.113.9",
            "240.0.0.1",
            "ff02::1",
            "2001:db8::1",
        ] {
            let address: std::net::IpAddr = text.parse().unwrap();
            assert!(is_internal_address(address), "{text}");
        }
        for text in ["8.8.8.8", "198.20.0.1", "140.82.112.3", "2606:4700::1111"] {
            let address: std::net::IpAddr = text.parse().unwrap();
            assert!(!is_internal_address(address), "{text}");
        }
    }

    #[test]
    fn first_request_to_an_ip_literal_is_refused() {
        let url = |text: &str| reqwest::Url::parse(text).unwrap();
        assert!(ensure_public_url(&url("http://169.254.169.254/latest/")).is_err());
        assert!(ensure_public_url(&url("http://localhost:9/")).is_err());
        assert!(ensure_public_url(&url("https://github.com/")).is_ok());
        assert!(get("http://169.254.169.254/latest/").call().is_err());
    }
}
