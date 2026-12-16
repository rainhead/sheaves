//! Transports that answer requests without a server, and the fixtures tests
//! share.

pub mod fixture;

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;

use crate::kimai::ServerError;
use crate::transport::{Method, Request, Response, Transport};

/// One response a [`StubTransport`] hands back.
#[derive(Clone)]
pub struct Scripted {
    pub status: u16,
    pub body: String,
    pub headers: Vec<(String, String)>,
}

impl Scripted {
    pub fn ok(body: &str) -> Self {
        Self::status(200, body)
    }

    pub fn status(status: u16, body: &str) -> Self {
        Self {
            status,
            body: body.to_string(),
            headers: Vec::new(),
        }
    }

    pub fn with_header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.to_string(), value.to_string()));
        self
    }
}

/// Hands back queued responses in order and records what was asked for, so tests
/// can assert on headers, paths and query strings.
pub struct StubTransport {
    scripted: Mutex<Vec<Scripted>>,
    requests: Mutex<Vec<Request>>,
}

impl StubTransport {
    pub fn new(scripted: Vec<Scripted>) -> Arc<Self> {
        Arc::new(Self {
            scripted: Mutex::new(scripted),
            requests: Mutex::new(Vec::new()),
        })
    }

    pub fn body(body: &str) -> Arc<Self> {
        Self::new(vec![Scripted::ok(body)])
    }

    pub fn request(&self, index: usize) -> Request {
        self.requests.lock().unwrap()[index].clone()
    }

    pub fn request_count(&self) -> usize {
        self.requests.lock().unwrap().len()
    }
}

#[async_trait]
impl Transport for StubTransport {
    async fn send(&self, request: Request) -> Result<Response, ServerError> {
        self.requests.lock().unwrap().push(request);
        let mut scripted = self.scripted.lock().unwrap();
        if scripted.is_empty() {
            return Err(ServerError::InvalidResponse);
        }
        let next = scripted.remove(0);
        Ok(Response {
            status: next.status,
            headers: next.headers,
            body: next.body.into_bytes(),
        })
    }
}

/// Passes requests to another transport, but parks those whose URL contains
/// `fragment` until the test releases them.
pub struct Held {
    inner: Arc<dyn Transport>,
    fragment: String,
    held: AtomicUsize,
    released: tokio::sync::watch::Sender<bool>,
}

impl Held {
    pub fn new(inner: Arc<dyn Transport>, fragment: &str) -> Arc<Self> {
        Arc::new(Self {
            inner,
            fragment: fragment.to_string(),
            held: AtomicUsize::new(0),
            released: tokio::sync::watch::channel(true).0,
        })
    }

    /// From now on, matching requests wait for `release`.
    pub fn hold(&self) {
        self.released.send_replace(false);
    }

    pub fn held(&self) -> usize {
        self.held.load(Ordering::SeqCst)
    }

    pub fn release(&self) {
        self.released.send_replace(true);
    }
}

#[async_trait]
impl Transport for Held {
    async fn send(&self, request: Request) -> Result<Response, ServerError> {
        if request.url.as_str().contains(&self.fragment) && !*self.released.borrow() {
            self.held.fetch_add(1, Ordering::SeqCst);
            let mut released = self.released.subscribe();
            released
                .wait_for(|released| *released)
                .await
                .expect("the transport outlives its requests");
        }
        self.inner.send(request).await
    }
}

/// Parks every request until the test releases it, so a drain can be caught with a
/// request in flight, which is when the queue is free to be changed under it.
pub struct GatedTransport {
    arrived: AtomicUsize,
    released: tokio::sync::watch::Sender<bool>,
    body: String,
}

impl GatedTransport {
    pub fn new(body: &str) -> Arc<Self> {
        Arc::new(Self {
            arrived: AtomicUsize::new(0),
            released: tokio::sync::watch::channel(false).0,
            body: body.to_string(),
        })
    }

    pub fn arrived(&self) -> usize {
        self.arrived.load(Ordering::SeqCst)
    }

    pub fn release_all(&self) {
        self.released.send_replace(true);
    }
}

#[async_trait]
impl Transport for GatedTransport {
    async fn send(&self, _request: Request) -> Result<Response, ServerError> {
        self.arrived.fetch_add(1, Ordering::SeqCst);
        let mut released = self.released.subscribe();
        released
            .wait_for(|released| *released)
            .await
            .expect("the transport outlives its requests");
        Ok(Response {
            status: 201,
            headers: Vec::new(),
            body: self.body.clone().into_bytes(),
        })
    }
}
