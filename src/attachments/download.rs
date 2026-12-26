//! Capped, timed media downloads
//!
//! Every channel attachment is fetched through [`fetch_capped`], so no body
//! is held in memory past its kind's size cap or the message's byte budget,
//! and no download outlives [`DOWNLOAD_TIMEOUT`]

use std::sync::atomic::{AtomicUsize, Ordering};

use crate::Result;

/// How long one media download may take
pub const DOWNLOAD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);
/// How long connecting for one media download may take
pub const DOWNLOAD_CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// A client for media downloads, with [`DOWNLOAD_TIMEOUT`] and
/// [`DOWNLOAD_CONNECT_TIMEOUT`]
#[must_use]
pub fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(DOWNLOAD_TIMEOUT)
        .connect_timeout(DOWNLOAD_CONNECT_TIMEOUT)
        .build()
        .unwrap_or_default()
}

/// The bytes one message's attachments may hold in memory together
///
/// Downloads run at once, so each reserves its bytes as they arrive and gives
/// them back if it fails
#[derive(Debug)]
pub struct Budget {
    remaining: AtomicUsize,
}

impl Budget {
    /// A budget of `bytes`
    #[must_use]
    pub const fn new(bytes: usize) -> Self {
        Self {
            remaining: AtomicUsize::new(bytes),
        }
    }

    /// What is left
    #[must_use]
    pub fn remaining(&self) -> usize {
        self.remaining.load(Ordering::SeqCst)
    }

    /// Take `bytes`, or nothing if fewer are left
    #[must_use]
    pub fn reserve(&self, bytes: usize) -> bool {
        let mut left = self.remaining.load(Ordering::SeqCst);
        loop {
            let Some(after) = left.checked_sub(bytes) else {
                return false;
            };
            match self.remaining.compare_exchange_weak(
                left,
                after,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => return true,
                Err(now) => left = now,
            }
        }
    }

    /// Give back `bytes` taken earlier
    pub fn release(&self, bytes: usize) {
        self.remaining.fetch_add(bytes, Ordering::SeqCst);
    }
}

/// Why a download was refused or failed
fn error(message: impl std::fmt::Display) -> crate::Error {
    crate::Error::Attachment(message.to_string())
}

/// Errors never name the URL, which may carry a token (a Telegram file URL
/// holds the bot's)
///
/// Send `request` with [`DOWNLOAD_TIMEOUT`] and read at most `cap` bytes of
/// its body, all within `budget`
///
/// A declared Content-Length over either limit is refused before reading,
/// and the body is counted as it arrives, so one without a Content-Length
/// stops at the limit too
///
/// # Errors
///
/// Returns error if the request fails, answers other than success, or the
/// body is over `cap` or past `budget`
pub async fn fetch_capped(
    request: reqwest::RequestBuilder,
    cap: usize,
    budget: &Budget,
) -> Result<Vec<u8>> {
    let mut response = request
        .timeout(DOWNLOAD_TIMEOUT)
        .send()
        .await
        .map_err(|e| error(format_args!("Download failed: {}", e.without_url())))?;
    if !response.status().is_success() {
        return Err(error(format_args!(
            "Download failed: {}",
            response.status()
        )));
    }

    let limit = cap.min(budget.remaining());
    let declared = response
        .content_length()
        .map(|length| usize::try_from(length).unwrap_or(usize::MAX));
    if declared.is_some_and(|length| length > limit) {
        return Err(over(cap));
    }

    // Grown as bytes arrive past the first megabyte, so a declared length
    // alone never sets aside more than that
    let mut data = Vec::with_capacity(declared.unwrap_or(0).min(limit).min(PREALLOCATE_MAX));
    let mut reserved = Reservation { budget, bytes: 0 };
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| error(format_args!("Read failed: {}", e.without_url())))?
    {
        if data.len() + chunk.len() > cap || !budget.reserve(chunk.len()) {
            return Err(over(cap));
        }
        reserved.bytes += chunk.len();
        data.extend_from_slice(&chunk);
    }
    reserved.keep();
    Ok(data)
}

/// Most bytes set aside for a body before any of it arrives
const PREALLOCATE_MAX: usize = 1024 * 1024;

/// Bytes a download took from its budget, given back when it ends without
/// finishing: on an error, or when its future is dropped mid-read (as a
/// message's screening deadline does)
struct Reservation<'a> {
    budget: &'a Budget,
    bytes: usize,
}

impl Reservation<'_> {
    /// The download finished: its bytes stay taken
    fn keep(mut self) {
        self.bytes = 0;
    }
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        self.budget.release(self.bytes);
    }
}

/// Bytes already in memory, taken from `budget` if they fit it and `cap`
///
/// # Errors
///
/// Returns error if `data` is over `cap` or past `budget`
pub fn take_capped(data: &[u8], cap: usize, budget: &Budget) -> Result<Vec<u8>> {
    if data.len() > cap || !budget.reserve(data.len()) {
        return Err(over(cap));
    }
    Ok(data.to_vec())
}

fn over(cap: usize) -> crate::Error {
    error(format_args!(
        "larger than {cap} bytes or the message's attachment budget"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A host that sends `first` bytes and then never finishes
    async fn stalling_host(first: usize) -> String {
        let app = axum::Router::new().route(
            "/stall",
            axum::routing::get(move || async move {
                let start = futures::stream::iter([Ok::<_, std::io::Error>(
                    axum::body::Bytes::from(vec![0; first]),
                )]);
                axum::body::Body::from_stream(futures::StreamExt::chain(
                    start,
                    futures::stream::pending(),
                ))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}/stall")
    }

    #[tokio::test]
    async fn a_dropped_download_gives_its_bytes_back() {
        let url = stalling_host(300).await;
        let budget = Budget::new(1000);
        let client = client();

        // Cut off mid-read, as a message's screening deadline does
        let fetch = fetch_capped(client.get(&url), 1000, &budget);
        let cut = tokio::time::timeout(std::time::Duration::from_millis(300), fetch).await;
        assert!(cut.is_err());
        assert_eq!(budget.remaining(), 1000);
    }

    #[tokio::test]
    async fn a_failed_download_never_names_its_url() {
        // Nothing listens on port 1, so the request fails
        let url = "http://127.0.0.1:1/bot123456:SECRET-BOT-TOKEN/getFile";
        let raw = client().get(url).send().await.unwrap_err();
        assert!(raw.to_string().contains("SECRET-BOT-TOKEN"), "{raw}");

        let err = client().get(url).send().await.unwrap_err();
        let shown = [
            crate::error::without_url(err).to_string(),
            crate::Error::from(client().get(url).send().await.unwrap_err()).to_string(),
            fetch_capped(client().get(url), 10, &Budget::new(10))
                .await
                .unwrap_err()
                .to_string(),
        ];
        for text in shown {
            assert!(!text.contains("SECRET-BOT-TOKEN"), "{text}");
            assert!(!text.contains("127.0.0.1"), "{text}");
        }
    }
}
