//! Small HTTP helper shared by registry fetches and archive downloads.

use std::time::Duration;

use loom_core::{ErrorKind, LoomError};

use crate::error::{PackageError, PackageResult};

/// Upper bounds so a slow or hostile registry cannot hang package operations
/// indefinitely or stream unbounded memory into the process.
const HTTP_TIMEOUT: Duration = Duration::from_secs(120);
const HTTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_DOWNLOAD_BYTES: u64 = 128 * 1024 * 1024;
/// Redirects allow cross-host HTTPS-to-HTTPS hops (for example GitHub
/// Releases redirecting to a CDN) while rejecting scheme downgrades and
/// cross-host plaintext HTTP redirects, and stopping after this many hops.
const MAX_REDIRECTS: usize = 5;

pub(crate) fn build_client() -> PackageResult<reqwest::Client> {
    build_client_with_timeout(HTTP_TIMEOUT)
}

fn build_client_with_timeout(timeout: Duration) -> PackageResult<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent(concat!("loom-packages/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(HTTP_CONNECT_TIMEOUT)
        .timeout(timeout)
        .redirect(redirect_policy())
        .build()
        .map_err(|error| {
            LoomError::new(
                ErrorKind::Network,
                format!("failed to initialize HTTP client: {error}"),
            )
            .into()
        })
}

fn redirect_policy() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        match inspect_redirect(attempt.previous(), attempt.url()) {
            Ok(()) => attempt.follow(),
            Err(reason) => attempt.error(reason),
        }
    })
}

/// Allows cross-host `https://` -> `https://` redirects while rejecting
/// `https://` -> `http://` downgrades and cross-host plaintext `http://`
/// redirects.
fn inspect_redirect(previous: &[reqwest::Url], next: &reqwest::Url) -> Result<(), &'static str> {
    if previous.len() > MAX_REDIRECTS {
        return Err("too many redirects");
    }
    let Some(last) = previous.last() else {
        return Ok(());
    };
    if last.scheme() == "https" {
        if next.scheme() != "https" {
            return Err("redirect changes scheme");
        }
        return Ok(());
    }
    if next.scheme() != last.scheme() {
        return Err("redirect changes scheme");
    }
    if next.host_str() != last.host_str()
        || next.port_or_known_default() != last.port_or_known_default()
    {
        return Err("redirect changes host");
    }
    Ok(())
}

pub(crate) async fn get_bytes(url: &str) -> PackageResult<Vec<u8>> {
    let client = build_client()?;
    fetch_bytes(&client, url).await
}

pub(crate) async fn fetch_bytes(client: &reqwest::Client, url: &str) -> PackageResult<Vec<u8>> {
    fetch_bytes_with_limit(client, url, MAX_DOWNLOAD_BYTES).await
}

async fn fetch_bytes_with_limit(
    client: &reqwest::Client,
    url: &str,
    max_bytes: u64,
) -> PackageResult<Vec<u8>> {
    let mut response = client.get(url).send().await.map_err(|error| {
        let context = format!("failed to fetch `{url}`");
        request_error(&context, error)
    })?;
    let status = response.status();
    if !status.is_success() {
        let kind = match status.as_u16() {
            401 => ErrorKind::Auth,
            403 => ErrorKind::Permission,
            404 => ErrorKind::NotFound,
            _ => ErrorKind::Upstream,
        };
        return Err(LoomError::new(
            kind,
            format!("request to `{url}` failed with HTTP {status}"),
        )
        .into());
    }
    if let Some(length) = response.content_length()
        && length > max_bytes
    {
        return Err(too_large(url, max_bytes));
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|error| {
        let context = format!("failed to read response body from `{url}`");
        request_error(&context, error)
    })? {
        if body.len() as u64 + chunk.len() as u64 > max_bytes {
            return Err(too_large(url, max_bytes));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

fn request_error(context: &str, error: reqwest::Error) -> PackageError {
    let kind = if error.is_timeout() {
        ErrorKind::Timeout
    } else {
        ErrorKind::Network
    };
    let mut message = format!("{context}: {error}");
    let mut source = std::error::Error::source(&error);
    while let Some(cause) = source {
        let rendered = cause.to_string();
        if !rendered.is_empty() && !message.contains(&rendered) {
            message.push_str(&format!(": {rendered}"));
        }
        source = cause.source();
    }
    PackageError::from(LoomError::new(kind, message))
}

fn too_large(url: &str, max_bytes: u64) -> PackageError {
    LoomError::new(
        ErrorKind::InvalidRequest,
        format!("response from `{url}` exceeds the {max_bytes} byte download limit"),
    )
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn fetch_bytes_times_out_a_stalled_response() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/slow"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_millis(300))
                    .set_body_string("late"),
            )
            .mount(&server)
            .await;
        let client = build_client_with_timeout(Duration::from_millis(50)).unwrap();
        let url = format!("{}/slow", server.uri());
        let error = fetch_bytes(&client, &url).await.unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Timeout, "{error:?}");
    }

    #[tokio::test]
    async fn fetch_bytes_rejects_bodies_over_the_download_limit() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/large"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(vec![b'x'; 64]))
            .mount(&server)
            .await;
        let client = build_client().unwrap();
        let url = format!("{}/large", server.uri());
        let error = fetch_bytes_with_limit(&client, &url, 32).await.unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidRequest, "{error:?}");
        assert!(error.to_string().contains("download limit"), "{error:?}");
    }

    #[tokio::test]
    async fn fetch_bytes_follows_same_origin_redirects() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/start"))
            .respond_with(ResponseTemplate::new(302).insert_header("location", "/target"))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/target"))
            .respond_with(ResponseTemplate::new(200).set_body_string("final"))
            .mount(&server)
            .await;
        let client = build_client().unwrap();
        let url = format!("{}/start", server.uri());
        let body = fetch_bytes(&client, &url).await.unwrap();
        assert_eq!(body, b"final");
    }

    #[tokio::test]
    async fn fetch_bytes_rejects_cross_host_redirects() {
        let start_server = MockServer::start().await;
        let other_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/start"))
            .respond_with(
                ResponseTemplate::new(302)
                    .insert_header("location", format!("{}/target", other_server.uri())),
            )
            .mount(&start_server)
            .await;
        Mock::given(method("GET"))
            .and(path("/target"))
            .respond_with(ResponseTemplate::new(200).set_body_string("target"))
            .mount(&other_server)
            .await;

        let client = build_client().unwrap();
        let url = format!("{}/start", start_server.uri());
        let error = fetch_bytes(&client, &url).await.unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Network, "{error:?}");
        assert!(error.to_string().contains("redirect"), "{error:?}");
        assert!(
            other_server.received_requests().await.unwrap().is_empty(),
            "cross-host redirect target must not be contacted"
        );
    }

    #[tokio::test]
    async fn fetch_bytes_caps_redirect_hops() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/loop"))
            .respond_with(ResponseTemplate::new(302).insert_header("location", "/loop"))
            .mount(&server)
            .await;
        let client = build_client().unwrap();
        let url = format!("{}/loop", server.uri());
        let error = fetch_bytes(&client, &url).await.unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Network, "{error:?}");
        assert!(
            error.to_string().contains("too many redirects"),
            "{error:?}"
        );
        assert_eq!(server.received_requests().await.unwrap().len(), 6);
    }

    #[test]
    fn redirect_policy_allows_https_cross_host_and_rejects_downgrades() {
        let https_origin = reqwest::Url::parse("https://example.invalid/start").unwrap();
        let https_next = reqwest::Url::parse("https://example.invalid/next").unwrap();
        let downgraded = reqwest::Url::parse("http://example.invalid/next").unwrap();
        let http_origin = reqwest::Url::parse("http://example.invalid/start").unwrap();
        let http_other_host = reqwest::Url::parse("http://other.invalid/next").unwrap();
        let https_other_port = reqwest::Url::parse("https://example.invalid:444/next").unwrap();
        let https_other_host = reqwest::Url::parse("https://cdn.invalid/archive.tar.gz").unwrap();
        let from_https = std::slice::from_ref(&https_origin);
        let from_http = std::slice::from_ref(&http_origin);
        let too_many = vec![https_origin.clone(); MAX_REDIRECTS + 1];
        let at_limit = vec![https_origin.clone(); MAX_REDIRECTS];
        assert_eq!(inspect_redirect(from_https, &https_next), Ok(()));
        assert_eq!(inspect_redirect(from_https, &https_other_host), Ok(()));
        assert_eq!(inspect_redirect(from_https, &https_other_port), Ok(()));
        assert_eq!(
            inspect_redirect(from_https, &downgraded),
            Err("redirect changes scheme")
        );
        assert_eq!(
            inspect_redirect(from_http, &https_next),
            Err("redirect changes scheme")
        );
        assert_eq!(
            inspect_redirect(from_http, &http_other_host),
            Err("redirect changes host")
        );
        assert_eq!(
            inspect_redirect(&too_many, &https_next),
            Err("too many redirects")
        );
        assert_eq!(inspect_redirect(&at_limit, &https_next), Ok(()));
    }
}
