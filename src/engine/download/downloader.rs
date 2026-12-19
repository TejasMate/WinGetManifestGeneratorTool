use std::{fmt, num::NonZeroUsize, thread, time::Duration};

use camino::Utf8Path;
use color_eyre::Result;
use futures_util::{StreamExt, TryStreamExt, stream};
use indicatif::{MultiProgress, ProgressBar, ProgressStyle};
use itertools::Itertools;
use reqwest::{
    Client, StatusCode,
    header::{CONTENT_DISPOSITION, CONTENT_TYPE, GetAll, HeaderMap, HeaderValue, USER_AGENT},
};
use sha2::{Digest, Sha256};
use thiserror::Error;
use tokio::io::{AsyncWriteExt, BufWriter};
use winget_types::Sha256String;

use super::{Download, DownloadedFile, Downloads, PreDownload};
use crate::engine::{
    analysis::{extensions::FileExtension, installers::msix_family::app_installer::AppInstaller},
    manifests::Url,
};

pub struct Downloader {
    client: Client,
    concurrent_downloads: NonZeroUsize,
    limits: DownloadLimits,
}

/// Limits on one installer download; `None` means no limit.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DownloadLimits {
    pub max_bytes: Option<u64>,
    pub timeout: Option<Duration>,
}

impl DownloadLimits {
    /// From `max_download_mb` and `download_timeout_secs`; 0 is no limit.
    pub fn new(max_download_mb: u64, download_timeout_secs: u64) -> Self {
        Self {
            max_bytes: (max_download_mb > 0).then(|| max_download_mb.saturating_mul(1024 * 1024)),
            timeout: (download_timeout_secs > 0)
                .then(|| Duration::from_secs(download_timeout_secs)),
        }
    }
}

/// A download stopped by a configured limit. It is not retried.
#[derive(Debug, Error)]
pub enum LimitError {
    #[error("{url} is {size} bytes, over the limit of {limit} bytes (download.max_download_mb)")]
    TooLarge { url: String, size: u64, limit: u64 },
    #[error("{url} took longer than {seconds} s (download.download_timeout_secs)")]
    TimedOut { url: String, seconds: u64 },
}

impl Downloader {
    const PROGRESS_TEMPLATE: &'static str = "{msg}\n{wide_bar:.magenta/black} {decimal_bytes:.green}/{decimal_total_bytes:.green} {decimal_bytes_per_sec:.red} eta {eta:.blue}";

    const INDETERMINATE_PROGRESS_TEMPLATE: &'static str =
        "{msg}\n{spinner} {decimal_bytes:.green} {decimal_bytes_per_sec:.red} {elapsed:.blue}";

    const PROGRESS_CHARS: &'static str = "───";

    const MAX_ATTEMPTS: u32 = 3;

    /// The most installers downloaded at once unless asked for more. Using every CPU core can
    /// saturate a home connection or disk and make large downloads time out.
    const DEFAULT_CONCURRENT_DOWNLOADS: usize = 4;

    const APPLICATION: &'static str = "application";

    const OCTET_STREAM: &'static str = "octet-stream";

    /// Creates a new Downloader with a maximum number of concurrent downloads of the number of
    /// logical cores the system has.
    ///
    /// # Errors
    ///
    /// Propagates the error from [`ClientBuilder::build`] which fails if a TLS backend cannot be
    /// initialized, or the resolver cannot load the system configuration.
    ///
    /// [`ClientBuilder::build`]: reqwest::ClientBuilder::build
    #[expect(unused)]
    pub fn new() -> reqwest::Result<Self> {
        Self::new_with_concurrent(Self::default_concurrent_downloads())
    }

    /// The default number of concurrent downloads: the CPU core count, capped at
    /// [`Self::DEFAULT_CONCURRENT_DOWNLOADS`].
    pub fn default_concurrent_downloads() -> NonZeroUsize {
        thread::available_parallelism()
            .unwrap_or(NonZeroUsize::MIN)
            .min(NonZeroUsize::new(Self::DEFAULT_CONCURRENT_DOWNLOADS).unwrap_or(NonZeroUsize::MIN))
    }

    /// Creates a new Downloader with a specified number of maximum concurrent downloads.
    ///
    /// # Errors
    ///
    /// Propagates the error from [`ClientBuilder::build`] which fails if a TLS backend cannot be
    /// initialized, or the resolver cannot load the system configuration.
    ///
    /// [`ClientBuilder::build`]: reqwest::ClientBuilder::build
    pub fn new_with_concurrent(concurrent_downloads: NonZeroUsize) -> reqwest::Result<Self> {
        Ok(Self {
            client: crate::http::hardened_builder()
                .default_headers(Self::headers())
                .referer(false)
                .build()?,
            concurrent_downloads,
            limits: {
                let download = &crate::settings().download;
                DownloadLimits::new(download.max_download_mb, download.download_timeout_secs)
            },
        })
    }

    /// Downloads the files at the given URLs to temporary files.
    ///
    /// A file is deleted when its [`DownloadedFile`] is dropped.
    pub async fn download<I>(&self, downloads: I) -> Result<Downloads>
    where
        I: IntoIterator<Item = Url>,
    {
        let multi_progress = MultiProgress::new();

        let downloaded_files = stream::iter(downloads.into_iter().unique())
            .map(|url| self.download_with_retries(url, &multi_progress))
            .buffer_unordered(self.concurrent_downloads.get())
            .try_collect::<Downloads>()
            .await?;

        multi_progress.clear()?;

        Ok(downloaded_files)
    }

    /// Downloads one URL, retrying transient failures (dropped connections,
    /// body read errors, timeouts, `408`/`429`/`5xx`) with exponential backoff.
    async fn download_with_retries(
        &self,
        url: Url,
        multi_progress: &MultiProgress,
    ) -> Result<DownloadedFile> {
        let mut attempt = 1;
        loop {
            let attempt_future = async {
                let download = self.pre_fetch(&self.client, url.clone()).await?;
                self.fetch(download, multi_progress).await
            };
            let result = match self.limits.timeout {
                Some(limit) => tokio::time::timeout(limit, attempt_future)
                    .await
                    .unwrap_or_else(|_| {
                        Err(LimitError::TimedOut {
                            url: url.to_string(),
                            seconds: limit.as_secs(),
                        }
                        .into())
                    }),
                None => attempt_future.await,
            };
            match result {
                Err(error) if Self::is_transient(&error) && attempt < Self::MAX_ATTEMPTS => {
                    tokio::time::sleep(Duration::from_secs(2 << attempt)).await;
                    attempt += 1;
                }
                Err(error) if Self::is_transient(&error) => {
                    return Err(error.wrap_err(format!(
                        "the download failed after {attempt} attempts; the connection to the server was interrupted or the server was unavailable"
                    )));
                }
                other => return other,
            }
        }
    }

    /// Whether an error is worth retrying.
    fn is_transient(error: &color_eyre::Report) -> bool {
        error.chain().any(|cause| {
            if let Some(error) = cause.downcast_ref::<reqwest::Error>() {
                return !error.is_builder() && !error.is_redirect();
            }
            cause
                .downcast_ref::<HttpStatusError>()
                .is_some_and(|error| error.is_transient())
        })
    }

    /// Returns a [`HeaderMap`] of the default headers pkgscout uses when downloading installers.
    ///
    /// * `user-agent`: `Microsoft-Delivery-Optimization/10.1`
    /// * `Sec-GPC`: `1`
    fn headers() -> HeaderMap {
        const MICROSOFT_DELIVERY_OPTIMIZATION: HeaderValue =
            HeaderValue::from_static("Microsoft-Delivery-Optimization/10.1");
        const SEC_GPC: &str = "Sec-GPC";

        let mut headers = HeaderMap::new();
        headers.insert(USER_AGENT, MICROSOFT_DELIVERY_OPTIMIZATION);
        headers.insert(SEC_GPC, HeaderValue::from(1));
        headers
    }

    fn check_content_types(
        download: &PreDownload,
        content_types: GetAll<HeaderValue>,
    ) -> Result<(), ContentTypeError> {
        if content_types.iter().next().is_none() {
            // Don't reject if no content type is provided
            return Ok(());
        }

        if content_types.iter().all(|content_type| {
            !content_type
                .as_bytes()
                .ends_with(Self::OCTET_STREAM.as_bytes())
                && !content_type
                    .as_bytes()
                    .starts_with(Self::APPLICATION.as_bytes())
        }) {
            return Err(ContentTypeError::new(download.clone(), content_types));
        }

        Ok(())
    }

    pub async fn pre_fetch(&self, client: &Client, url: Url) -> Result<Download> {
        // Before any request, including the HTTPS probe below.
        crate::http::ensure_public_url(&url).map_err(|message| color_eyre::eyre::eyre!(message))?;

        let mut pre_download: PreDownload = url.into();

        pre_download.convert_to_github_versioned().await?;

        pre_download.upgrade_to_https(client).await;

        loop {
            let target = (***pre_download.url()).clone();
            crate::http::ensure_public_url(&target)
                .map_err(|message| color_eyre::eyre::eyre!(message))?;
            let res = client.get(target).send().await?;

            if let Err(err) = res.error_for_status_ref() {
                return Err(HttpStatusError {
                    url: err
                        .url()
                        .map(|url| url.as_str().to_owned())
                        .unwrap_or_default(),
                    status: err.status().unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
                }
                .into());
            }

            // Check that we're downloading an application
            Self::check_content_types(&pre_download, res.headers().get_all(CONTENT_TYPE))?;

            let file_name = pre_download
                .file_name(res.url(), res.headers().get(CONTENT_DISPOSITION))
                .into_owned();

            let file_extension = if let Some(extension) = Utf8Path::new(&file_name).extension() {
                Some(extension.parse()?)
            } else {
                None
            };

            if file_extension.is_some_and(FileExtension::is_app_installer) {
                *pre_download.url_mut() = AppInstaller::fetch_main_url(res).await?.into();
                continue;
            }

            return Ok(Download::new(pre_download.into_url(), file_name, res));
        }
    }

    pub async fn fetch(
        &self,
        mut download: Download,
        multi_progress: &MultiProgress,
    ) -> Result<DownloadedFile> {
        let last_modified = download.last_modified();

        if let (Some(limit), Some(size)) = (self.limits.max_bytes, download.content_length())
            && size > limit
        {
            return Err(LimitError::TooLarge {
                url: download.to_string(),
                size,
                limit,
            }
            .into());
        }

        let progress_bar = match download.content_length() {
            Some(len) => ProgressBar::new(len).with_style(
                ProgressStyle::with_template(Self::PROGRESS_TEMPLATE)?
                    .progress_chars(Self::PROGRESS_CHARS),
            ),
            None => ProgressBar::no_length().with_style(ProgressStyle::with_template(
                Self::INDETERMINATE_PROGRESS_TEMPLATE,
            )?),
        };

        let progress =
            multi_progress.add(progress_bar.with_message(format!("Downloading {download}")));

        // Create a temporary file
        let temp_file = tempfile::tempfile()?;
        let file = tokio::fs::File::from_std(temp_file.try_clone()?);
        let mut buf_writer = BufWriter::new(file);

        let mut stream = download
            .response
            .take()
            .ok_or_else(|| color_eyre::eyre::eyre!("the download response was already read"))?
            .bytes_stream();

        let mut hasher = Sha256::new();

        // Download the chunks asynchronously
        let mut received: u64 = 0;
        while let Some(chunk) = stream.next().await.transpose()? {
            received += chunk.len() as u64;
            if let Some(limit) = self.limits.max_bytes
                && received > limit
            {
                progress.abandon();
                return Err(LimitError::TooLarge {
                    url: download.to_string(),
                    size: received,
                    limit,
                }
                .into());
            }
            progress.inc(chunk.len() as u64);
            hasher.update(&chunk);
            buf_writer.write_all(&chunk).await?;
        }

        buf_writer.shutdown().await?;

        let sha_256 = hasher.finalize();
        progress.finish();

        Ok(DownloadedFile {
            download,
            file: temp_file,
            sha_256: Sha256String::from_digest(&sha_256),
            last_modified,
        })
    }
}

/// A non-success HTTP status returned while downloading.
#[derive(Debug, Error)]
#[error("{url} returned {status}")]
struct HttpStatusError {
    url: String,
    status: StatusCode,
}

impl HttpStatusError {
    fn is_transient(&self) -> bool {
        self.status.is_server_error()
            || self.status == StatusCode::TOO_MANY_REQUESTS
            || self.status == StatusCode::REQUEST_TIMEOUT
    }
}

#[derive(Debug, Error)]
pub struct ContentTypeError {
    download: PreDownload,
    content_types: Vec<HeaderValue>,
}

impl ContentTypeError {
    pub fn new<D, I, C>(download: D, content_types: I) -> Self
    where
        D: Into<PreDownload>,
        I: IntoIterator<Item = C>,
        C: Into<HeaderValue>,
    {
        Self {
            download: download.into(),
            content_types: content_types.into_iter().map(C::into).collect(),
        }
    }
}

impl fmt::Display for ContentTypeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut content_types = self
            .content_types
            .iter()
            .flat_map(HeaderValue::to_str)
            .map(|content_type| format!("{content_type:?}"))
            .collect::<Vec<_>>();
        let content_types = match content_types.pop() {
            Some(last) if !content_types.is_empty() => {
                format!("{} and {last}", content_types.join(", "))
            }
            last => last.unwrap_or_default(),
        };
        write!(
            f,
            "The content type for {} was {content_types} but an {} or {} content type was expected",
            self.download,
            Downloader::APPLICATION,
            Downloader::OCTET_STREAM
        )
    }
}

#[cfg(test)]
mod tests {

    #[tokio::test]
    async fn internal_ip_literal_is_refused_before_any_connection() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let url = Url::parse(&format!("http://127.0.0.1:{port}/app.exe")).unwrap();
        let downloader = super::Downloader::new_with_concurrent(
            super::Downloader::default_concurrent_downloads(),
        )
        .unwrap();
        let Err(error) = downloader.pre_fetch(&downloader.client, url.into()).await else {
            panic!("an internal address must be refused");
        };
        assert!(error.to_string().contains("internal address"), "{error}");
        // Nothing connected, not even the HTTPS probe.
        assert!(matches!(
            listener.accept(),
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock
        ));
    }
    use reqwest::header::HeaderValue;
    use rstest::rstest;
    use url::Url;

    use super::{ContentTypeError, HttpStatusError, PreDownload};

    #[test]
    fn default_concurrent_downloads_is_capped() {
        let count = super::Downloader::default_concurrent_downloads().get();
        assert!((1..=4).contains(&count), "{count}");
    }

    #[test]
    fn limits_are_off_at_zero() {
        use super::DownloadLimits;
        let off = DownloadLimits::new(0, 0);
        assert_eq!(off.max_bytes, None);
        assert_eq!(off.timeout, None);
        let on = DownloadLimits::new(2, 30);
        assert_eq!(on.max_bytes, Some(2 * 1024 * 1024));
        assert_eq!(on.timeout, Some(std::time::Duration::from_secs(30)));
    }

    #[test]
    fn a_limit_error_is_not_retried() {
        let error: color_eyre::Report = super::LimitError::TimedOut {
            url: "https://example.com/a.exe".into(),
            seconds: 5,
        }
        .into();
        assert!(!super::Downloader::is_transient(&error));
    }

    #[test]
    fn only_server_side_statuses_are_transient() {
        let status = |status: u16| HttpStatusError {
            url: "https://example.com/a.exe".into(),
            status: reqwest::StatusCode::from_u16(status).unwrap(),
        };
        assert!(status(503).is_transient());
        assert!(status(429).is_transient());
        assert!(!status(404).is_transient());
        assert!(!status(403).is_transient());
    }

    #[rstest]
    #[case(&["text/html"], r#""text/html""#)]
    #[case(&["text/html", "text/plain"], r#""text/html" and "text/plain""#)]
    #[case(
        &["text/html", "text/plain", "image/png"],
        r#""text/html", "text/plain" and "image/png""#
    )]
    fn content_type_list(#[case] content_types: &[&'static str], #[case] expected: &str) {
        let download =
            PreDownload::new(Url::parse("https://example.com/setup.exe").unwrap().into());
        let error = ContentTypeError::new(
            download,
            content_types.iter().copied().map(HeaderValue::from_static),
        );

        let message = error.to_string();
        assert!(
            message.contains(&format!(" was {expected} but ")),
            "{message}"
        );
    }
}
