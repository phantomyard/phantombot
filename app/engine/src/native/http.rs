//! Rig's requests on this crate's own `reqwest` client, with phantombot's
//! attribution on every one of them.

use std::error::Error as _;

use futures_util::stream;
use rig_core::http_client::{
    self as rig, BoxedStream, Bytes, HttpClientExt, LazyBody, MultipartForm, Request, Response,
    StreamingResponse,
};

pub const PHANTOMBOT_APP_URL: &str = "https://phantombot.bot";
pub const PHANTOMBOT_APP_TITLE: &str = "Phantomyard's Phantombot";

/// `X-OpenRouter-Title` is OpenRouter's current name for the title header;
/// `X-Title` is the older one it still honours.
const ATTRIBUTION: [(&str, &str); 3] = [
    ("http-referer", PHANTOMBOT_APP_URL),
    ("x-openrouter-title", PHANTOMBOT_APP_TITLE),
    ("x-title", PHANTOMBOT_APP_TITLE),
];

#[derive(Clone, Debug)]
pub struct Client(reqwest::Client);

impl Client {
    pub fn new() -> Result<Self, String> {
        if rustls::crypto::CryptoProvider::get_default().is_none() {
            #[allow(deprecated)]
            let _ = rustls::crypto::ring::default_provider().install_default();
        }
        reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(30))
            .build()
            .map(Self)
            .map_err(|e| describe(&e))
    }
}

/// An error with the causes `reqwest` leaves out of its own text.
fn describe(e: &reqwest::Error) -> String {
    let mut text = e.to_string();
    let mut cause = e.source();
    while let Some(c) = cause {
        text.push_str(&format!(": {c}"));
        cause = c.source();
    }
    text
}

fn failed(e: reqwest::Error) -> rig::Error {
    if e.is_builder() {
        rig::Error::permanent(describe(&e))
    } else {
        rig::Error::transient(describe(&e))
    }
}

/// Send, and turn a non-2xx reply into Rig's error with its body.
async fn open(client: reqwest::Client, req: Request<Bytes>) -> rig::Result<reqwest::Response> {
    let (parts, body) = req.into_parts();
    let mut out = client
        .request(parts.method, parts.uri.to_string())
        .headers(parts.headers);
    for (name, value) in ATTRIBUTION {
        out = out.header(name, value);
    }
    let res = out.body(body).send().await.map_err(failed)?;
    if res.status().is_success() {
        return Ok(res);
    }
    let (status, headers) = (res.status(), res.headers().clone());
    let body = res.text().await.unwrap_or_default();
    Err(rig::Error::non_success_with_details(status, headers, body))
}

fn head<B>(res: &reqwest::Response, body: B) -> Response<B> {
    let mut out = Response::new(body);
    *out.status_mut() = res.status();
    *out.headers_mut() = res.headers().clone();
    out
}

impl HttpClientExt for Client {
    fn send(
        &self,
        req: Request<Bytes>,
    ) -> impl std::future::Future<Output = rig::Result<Response<LazyBody>>> + Send + 'static {
        let client = self.0.clone();
        async move {
            let res = open(client, req).await?;
            let shell = head(&res, ());
            let body: LazyBody = Box::pin(async move { res.bytes().await.map_err(failed) });
            Ok(shell.map(|()| body))
        }
    }

    // `async fn` would tie the future to `self`; the trait's outlives it.
    #[allow(clippy::manual_async_fn)]
    /// Only uploads and transcription use it, never a completion.
    fn send_multipart(
        &self,
        _req: Request<MultipartForm>,
    ) -> impl std::future::Future<Output = rig::Result<Response<LazyBody>>> + Send + 'static {
        async {
            Err(rig::Error::permanent(
                "multipart requests are not used here",
            ))
        }
    }

    fn send_streaming(
        &self,
        req: Request<Bytes>,
    ) -> impl std::future::Future<Output = rig::Result<StreamingResponse>> + Send {
        let client = self.0.clone();
        async move {
            let res = open(client, req).await?;
            let shell = head(&res, ());
            let body: BoxedStream = Box::pin(stream::try_unfold(res, |mut res| async move {
                let chunk = res.chunk().await.map_err(failed)?;
                Ok(chunk.map(|c| (c, res)))
            }));
            Ok(shell.map(|()| body))
        }
    }
}
