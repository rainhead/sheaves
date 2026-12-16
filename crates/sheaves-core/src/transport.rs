//! The seam between the Kimai client and the network: requests and responses as
//! plain values, so tests can answer them without a server.

use std::time::Duration;

use async_trait::async_trait;
use url::Url;

use crate::kimai::ServerError;

/// Sent with every request, so the server's logs say what made it.
pub const USER_AGENT: &str = "Sheaves (https://github.com/rainhead/sheaves)";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    Get,
    Post,
    Patch,
    Delete,
}

impl Method {
    pub fn as_str(self) -> &'static str {
        match self {
            Method::Get => "GET",
            Method::Post => "POST",
            Method::Patch => "PATCH",
            Method::Delete => "DELETE",
        }
    }
}

/// An HTTP request, as the client hands it to a transport.
#[derive(Clone, Debug)]
pub struct Request {
    pub method: Method,
    pub url: Url,
    pub headers: Vec<(String, String)>,
    pub body: Option<Vec<u8>>,
}

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    /// The JSON body, for tests that assert what was sent.
    pub fn json(&self) -> serde_json::Value {
        self.body
            .as_deref()
            .and_then(|body| serde_json::from_slice(body).ok())
            .unwrap_or(serde_json::Value::Null)
    }
}

#[derive(Clone, Debug)]
pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Response {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

/// The seam between the client and the network, so tests can answer requests
/// without a live server.
#[async_trait]
pub trait Transport: Send + Sync {
    async fn send(&self, request: Request) -> Result<Response, ServerError>;
}

/// The real network, through reqwest: the system TLS on a Mac, rustls elsewhere.
pub struct HttpTransport {
    client: reqwest::Client,
}

impl HttpTransport {
    pub fn new() -> Self {
        Self {
            // A connection that dies silently, on a sleeping laptop or behind a
            // captive portal, would otherwise hold the request until the operating
            // system gives up, and every sync and queued change waits behind it. A
            // timeout is a network failure, which the queue retries.
            client: reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(10))
                .timeout(Duration::from_secs(30))
                .build()
                .expect("a TLS backend is compiled in"),
        }
    }
}

impl Default for HttpTransport {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Transport for HttpTransport {
    async fn send(&self, request: Request) -> Result<Response, ServerError> {
        let method = reqwest::Method::from_bytes(request.method.as_str().as_bytes())
            .expect("a standard method");
        let mut builder = self.client.request(method, request.url);
        for (name, value) in &request.headers {
            builder = builder.header(name, value);
        }
        if let Some(body) = request.body {
            builder = builder.body(body);
        }
        let response = builder.send().await.map_err(|error| {
            if error.is_builder() {
                // The request could not even be put together, which here means a
                // header would not encode: a token pasted with an invisible
                // character. No retry can send it; the credentials need fixing.
                ServerError::Unauthorized
            } else {
                ServerError::Network {
                    reason: error.to_string(),
                }
            }
        })?;
        let status = response.status().as_u16();
        let headers = response
            .headers()
            .iter()
            .filter_map(|(name, value)| {
                value
                    .to_str()
                    .ok()
                    .map(|value| (name.to_string(), value.to_string()))
            })
            .collect();
        let body = response
            .bytes()
            .await
            .map_err(|error| ServerError::Network {
                reason: error.to_string(),
            })?
            .to_vec();
        Ok(Response {
            status,
            headers,
            body,
        })
    }
}

/// Seconds the server asks us to wait, or fifteen when the header is missing or
/// unreadable.
pub(crate) fn retry_after(response: &Response) -> f64 {
    response
        .header("Retry-After")
        .and_then(|value| value.trim().parse::<f64>().ok())
        .filter(|seconds| seconds.is_finite() && *seconds >= 0.0)
        .unwrap_or(15.0)
}
