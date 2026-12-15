//! Read cloud responses without logging credentials or response payloads.
use reqwest::{Client, RequestBuilder, Response};
use std::time::{Duration, Instant};

pub(crate) enum Reply {
    HttpError(Response),
    Data(Vec<u8>),
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct Interrupted(String);

async fn once(request: RequestBuilder, label: &str) -> anyhow::Result<Reply> {
    let start = Instant::now();
    let mut response = request.send().await.map_err(|err| {
        let stage = if err.is_connect() { "connect" } else { "send/headers" };
        let reason = if err.is_timeout() { "timeout" } else { "failure" };
        let detail = format!("{label}: {stage} {reason} after {:.2}s", start.elapsed().as_secs_f64());
        if err.is_builder() || err.is_redirect() {
            anyhow::anyhow!("{detail}: invalid request or redirect")
        } else {
            anyhow::Error::new(err.without_url()).context(Interrupted(detail))
        }
    })?;
    let status = response.status();
    if !status.is_success() {
        return Ok(Reply::HttpError(response));
    }
    crate::platform_api::log_rate_limit(&response);
    let mut data = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|err| {
        let reason = if err.is_timeout() { "timeout" } else { "interrupted" };
        let detail = format!(
            "{label}: HTTP {status}, body {reason} after {:.2}s, received {} bytes",
            start.elapsed().as_secs_f64(), data.len()
        );
        anyhow::Error::new(err.without_url()).context(Interrupted(detail))
    })? {
        data.extend_from_slice(&chunk);
    }
    Ok(Reply::Data(data))
}

// The caller owns the budget across HTTP status retries. Never retry a write
// when the server could have processed the original request.
pub(crate) async fn fetch(
    client: &Client,
    timeout: Duration,
    label: &str,
    retry_available: &mut bool,
    build: impl Fn(&Client) -> RequestBuilder,
) -> anyhow::Result<Reply> {
    match once(build(client), label).await {
        Err(err) if *retry_available && err.is::<Interrupted>() => {
            *retry_available = false;
            log::debug!("{err:#}, retrying once on a fresh connection");
            tokio::time::sleep(Duration::from_millis(500)).await;
            let fresh = Client::builder().timeout(timeout).build()?;
            once(build(&fresh), label).await
                .map_err(|second| second.context(format!("first attempt: {err:#}, retry failed")))
        }
        result => result,
    }
}
