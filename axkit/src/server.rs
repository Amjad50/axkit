use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::extract::{ConnectInfo, DefaultBodyLimit, MatchedPath, Request};
use axum::http::{Extensions, HeaderMap, HeaderValue, Method, StatusCode, Version, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use hyper_util::server::conn::auto::Builder;
use hyper_util::server::graceful::GracefulShutdown;
use hyper_util::service::TowerToHyperService;
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tokio::time::{Instant, sleep, timeout_at};
use tokio_util::sync::CancellationToken;
use tower::Layer;
use tower_http::catch_panic::CatchPanicLayer;
use tower_http::compression::CompressionLayer;
use tower_http::compression::predicate::{DefaultPredicate, Predicate};
use tower_http::set_header::SetResponseHeaderLayer;
use tower_http::timeout::TimeoutLayer;
use tower_http::trace::TraceLayer;
use utoipa::openapi::{Info, OpenApi, Paths};
use utoipa_axum::router::OpenApiRouter;

use crate::{ApiError, Route};

type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send>>;
type Task = Box<dyn FnOnce(CancellationToken) -> BoxFuture<Result<(), String>> + Send>;
type Check = Box<dyn Fn() -> BoxFuture<Result<(), String>> + Send + Sync>;

/// Builds the OpenAPI document from every `#[get]`/`#[post]`/... route in the binary.
pub fn openapi(title: &str, version: &str) -> serde_json::Value {
    collect(title, version, TIMEOUT, None).1
}

/// serde always writes every field of a response (as `null` when empty), but utoipa marks
/// `Option` fields optional. Mark all properties required in schemas that only appear in
/// responses, so generated clients see `T | null` instead of `T | null | undefined`.
/// Schemas also reachable from request bodies or parameters keep their optional fields.
fn require_response_fields(spec: &mut serde_json::Value) {
    use serde_json::Value;
    use std::collections::HashSet;

    fn refs(value: &Value, schemas: &Value, found: &mut HashSet<String>) {
        match value {
            Value::Object(map) => {
                if let Some(name) = map.get("$ref").and_then(Value::as_str).and_then(|r| r.rsplit('/').next())
                    && found.insert(name.to_string())
                    && let Some(schema) = schemas.get(name)
                {
                    refs(schema, schemas, found);
                }
                map.values().for_each(|v| refs(v, schemas, found));
            }
            Value::Array(items) => items.iter().for_each(|v| refs(v, schemas, found)),
            _ => {}
        }
    }

    fn require(value: &mut Value) {
        match value {
            Value::Object(map) => {
                if let Some(Value::Object(props)) = map.get("properties") {
                    let names = props.keys().cloned().map(Value::String).collect();
                    map.insert("required".into(), Value::Array(names));
                }
                map.values_mut().for_each(require);
            }
            Value::Array(items) => items.iter_mut().for_each(require),
            _ => {}
        }
    }

    let schemas = spec.pointer("/components/schemas").cloned().unwrap_or_default();
    let mut request = HashSet::new();
    for item in spec["paths"].as_object_mut().into_iter().flat_map(|p| p.values_mut()) {
        for op in item.as_object_mut().into_iter().flat_map(|o| o.values_mut()) {
            for key in ["requestBody", "parameters"] {
                if let Some(value) = op.get(key) {
                    refs(value, &schemas, &mut request);
                }
            }
            if let Some(responses) = op.get_mut("responses") {
                require(responses);
            }
        }
    }
    if let Some(Value::Object(schemas)) = spec.pointer_mut("/components/schemas") {
        for (_, schema) in schemas.iter_mut().filter(|(name, _)| !request.contains(*name)) {
            require(schema);
        }
    }
}

fn collect(title: &str, version: &str, timeout: Duration, only: Option<&[&str]>) -> (Router, serde_json::Value) {
    let mut routes = OpenApiRouter::with_openapi(OpenApi::new(Info::new(title, version), Paths::new()));
    for route in inventory::iter::<Route> {
        let alone = (route.register)(OpenApiRouter::new(), timeout).into_openapi().paths.paths;
        if only.is_none_or(|only| alone.keys().all(|path| only.contains(&path.as_str()))) {
            routes = (route.register)(routes, timeout);
        }
    }
    let (router, openapi) = routes.split_for_parts();
    for path in only.unwrap_or_default() {
        assert!(openapi.paths.paths.contains_key(*path), "Server::only: no route has the path {path}");
    }
    let mut spec = serde_json::to_value(openapi).expect("OpenAPI serializes");
    require_response_fields(&mut spec);
    (router, spec)
}

/// How long a handler may take to answer, unless `Server::timeout` or the route says otherwise.
const TIMEOUT: Duration = Duration::from_secs(30);
/// How long shutdown waits, unless `Server::shutdown_timeout` says otherwise.
const SHUTDOWN: Duration = Duration::from_secs(10);

/// How long a connection may stay open without a complete request, also between two requests. Longer
/// than proxies keep an unused connection (Caddy: 2 minutes), so a proxy never sends a request into
/// one that is just closing.
const QUIET: Duration = Duration::from_secs(150);

/// HTTP server with auto-registered routes, OpenAPI, docs, health checks and background tasks.
///
/// Handlers can take `Extension<CancellationToken>`, cancelled when shutdown begins. Long uploads
/// should save their position then, and long-lived responses (server-sent events, streams) should
/// end; `shutdown_timeout` is how long they have.
pub struct Server {
    title: String,
    version: String,
    body_limit: usize,
    timeout: Duration,
    shutdown_timeout: Duration,
    max_connections: usize,
    extra: Router,
    layers: Vec<Box<dyn FnOnce(Router) -> Router + Send>>,
    tasks: Vec<(String, Task)>,
    checks: Vec<(String, Check)>,
    shutdown: CancellationToken,
    only: Option<&'static [&'static str]>,
    #[cfg(feature = "check")]
    check_responses: bool,
}

impl Server {
    pub fn new(title: impl Into<String>, version: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            version: version.into(),
            body_limit: 2 * 1024 * 1024,
            timeout: TIMEOUT,
            shutdown_timeout: SHUTDOWN,
            max_connections: 10_000,
            extra: Router::new(),
            layers: Vec::new(),
            tasks: Vec::new(),
            checks: Vec::new(),
            shutdown: CancellationToken::new(),
            only: None,
            #[cfg(feature = "check")]
            check_responses: false,
        }
    }

    /// Makes `axkit::State<T>` available to every route.
    pub fn state<T: Clone + Send + Sync + 'static>(mut self, value: T) -> Self {
        self.layers.push(Box::new(move |r| r.layer(axum::Extension(value))));
        self
    }

    /// Only the routes with these paths, for a second server in the same program: a port for strangers,
    /// for example. Nothing else is there, also no `/api/docs`, `/api/openapi.json`, `/healthz` and
    /// `/readyz`. What `router` adds stays. The paths are written as in the macros.
    ///
    /// ```
    /// # use axkit::{Server, prelude::*};
    /// #[get("/api/shared/{id}")]
    /// async fn shared(Path(id): Path<u32>) -> String {
    ///     format!("number {id}")
    /// }
    ///
    /// Server::new("Notes", "1").only(&["/api/shared/{id}"]).into_router();
    /// ```
    ///
    /// Building the server panics if no route has one of the paths, so a typing mistake does not stay
    /// unnoticed.
    pub fn only(mut self, paths: &'static [&'static str]) -> Self {
        self.only = Some(paths);
        self
    }

    /// Something around every route, such as `axum::middleware::from_fn` or a tower layer. It sees
    /// every answer as it is sent, with the errors already as JSON, but not compressed yet. The last
    /// one added is the outermost.
    ///
    /// ```
    /// # use axkit::{Server, axum::{extract::Request, middleware}};
    /// Server::new("Notes", "1").layer(|routes| {
    ///     routes.layer(middleware::map_request(|request: Request| async { request }))
    /// });
    /// ```
    pub fn layer(mut self, add: impl FnOnce(Router) -> Router + Send + 'static) -> Self {
        self.layers.push(Box::new(add));
        self
    }

    pub fn body_limit(mut self, bytes: usize) -> Self {
        self.body_limit = bytes;
        self
    }

    /// How long a handler may take to answer (30 seconds by default). Sending the answer is not
    /// limited, so downloads may take longer. A route sets its own limit with `timeout = seconds`
    /// or `timeout = none`.
    pub fn timeout(mut self, limit: Duration) -> Self {
        self.timeout = limit;
        self
    }

    /// How long open connections and tasks together have to finish after a shutdown begins
    /// (10 seconds by default). Docker kills a container after 10 seconds unless its
    /// `stop_grace_period` is longer.
    pub fn shutdown_timeout(mut self, limit: Duration) -> Self {
        self.shutdown_timeout = limit;
        self
    }

    /// How many connections may be open at once (10,000 by default). Others wait until one closes.
    /// Each needs an open file, so keep it well below what the system allows (`ulimit -n`), or the
    /// rest of the program cannot open files any more.
    pub fn max_connections(mut self, limit: usize) -> Self {
        self.max_connections = limit;
        self
    }

    /// Plain axum routes (static files, fallbacks) merged after the API routes.
    pub fn router(mut self, router: Router) -> Self {
        self.extra = self.extra.merge(router);
        self
    }

    /// A long-running task. It must return when the token is cancelled.
    /// An error from any task shuts the whole server down.
    pub fn task<F, Fut, E>(mut self, name: &str, f: F) -> Self
    where
        F: FnOnce(CancellationToken) -> Fut + Send + 'static,
        Fut: Future<Output = Result<(), E>> + Send + 'static,
        E: std::fmt::Display,
    {
        self.tasks.push((name.into(), Box::new(move |token| Box::pin(async move { f(token).await.map_err(|e| e.to_string()) }))));
        self
    }

    /// A readiness check for `/readyz`.
    pub fn ready<F, Fut>(mut self, name: &str, check: F) -> Self
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(), String>> + Send + 'static,
    {
        self.checks.push((name.into(), Box::new(move || Box::pin(check()))));
        self
    }

    /// For tests: panics when an answer of an API route is not what the OpenAPI document says. It
    /// looks at the status, the type of the body, missing fields and fields nobody described.
    #[cfg(feature = "check")]
    pub fn check_responses(mut self) -> Self {
        self.check_responses = true;
        self
    }

    /// The fully assembled router, without serving it (used by tests).
    pub fn into_router(self) -> Router {
        self.build().0
    }

    fn build(self) -> (Router, Vec<(String, Task)>, CancellationToken) {
        let (api, spec) = collect(&self.title, &self.version, self.timeout, self.only);
        let checks = std::sync::Arc::new(self.checks);
        let api = api.layer(CatchPanicLayer::custom(panicked)).layer(middleware::map_response(describe_error));
        #[cfg(feature = "check")]
        let api = if self.check_responses { crate::check::layer(api, &spec) } else { api };
        let spec = spec.to_string();
        let api = api
            .layer(SetResponseHeaderLayer::if_not_present(header::CACHE_CONTROL, HeaderValue::from_static("private, no-store")))
            .layer(middleware::from_fn(same_origin));
        let about = Router::new()
            .route("/api/openapi.json", get(move || async move { ([(header::CONTENT_TYPE, "application/json")], spec) }))
            .route("/healthz", get(|| async { "ok" }))
            .route(
                "/readyz",
                get(move || {
                    let checks = checks.clone();
                    async move {
                        for (name, check) in checks.iter() {
                            if let Err(e) = check().await {
                                return ApiError::new(StatusCode::SERVICE_UNAVAILABLE, format!("{name}: {e}")).into_response();
                            }
                        }
                        "ready".into_response()
                    }
                }),
            );
        let about = if self.only.is_none() { about } else { Router::new() };
        // API routes carry their own time limit, so it is added to all the others only.
        let mut router =
            about.merge(self.extra).layer(TimeoutLayer::with_status_code(StatusCode::REQUEST_TIMEOUT, self.timeout)).merge(api);
        #[cfg(feature = "docs")]
        if self.only.is_none() {
            router = router.merge(docs(&self.title));
        }
        for layer in self.layers {
            router = layer(router);
        }
        let router = router
            .layer(axum::Extension(self.shutdown.clone()))
            .layer(DefaultBodyLimit::max(self.body_limit))
            .layer(CompressionLayer::new().compress_when(DefaultPredicate::new().and(is_text)))
            .layer(TraceLayer::new_for_http().make_span_with(|req: &Request| {
                let route = req.extensions().get::<MatchedPath>().map(|p| p.as_str());
                let name = route.map_or_else(|| req.method().to_string(), |r| format!("{} {r}", req.method()));
                let route = route.unwrap_or("-");
                tracing::info_span!("http", otel.name = %name, method = %req.method(), route, path = %req.uri().path())
            }));
        (router, self.tasks, self.shutdown)
    }

    /// Binds `addr` and serves until Ctrl-C/SIGTERM or until a task ends, then lets work in
    /// progress finish.
    pub async fn serve(self, addr: SocketAddr) -> Result<(), String> {
        let listener = TcpListener::bind(addr).await.map_err(|e| format!("{addr}: {e}"))?;
        self.serve_on(listener).await
    }

    /// Like `serve`, on a listener you opened yourself (a random port in tests, for example).
    pub async fn serve_on(self, listener: TcpListener) -> Result<(), String> {
        let addr = listener.local_addr().map_err(|e| e.to_string())?;
        tracing::info!(%addr, "{} listening", self.title);
        let (limit, max_connections) = (self.shutdown_timeout, self.max_connections);
        let (router, tasks, token) = self.build();
        let mut set = JoinSet::new();
        for (name, task) in tasks {
            let token = token.clone();
            set.spawn(async move {
                // Stops the server when the task ends, even by a panic.
                let _stop = token.clone().drop_guard();
                let result = task(token).await;
                if let Err(e) = &result {
                    tracing::error!(task = %name, error = %e, "task failed; shutting down");
                }
                result.map_err(|e| format!("{name}: {e}"))
            });
        }
        let server = accept(listener, router, max_connections, token.clone());
        let server = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(server));
        tokio::select! { _ = shutdown_signal() => token.cancel(), _ = token.cancelled() => {} }

        let deadline = Instant::now() + limit;
        if timeout_at(deadline, server).await.is_err() {
            tracing::warn!("connections still open after {limit:?}; closing them");
        }
        let mut failure = None;
        while let Ok(Some(joined)) = timeout_at(deadline, set.join_next()).await {
            if let Err(e) = joined.unwrap_or_else(|e| Err(e.to_string())) {
                failure.get_or_insert(e);
            }
        }
        failure.map_or(Ok(()), Err)
    }
}

/// Like `axum::serve`, but with limits: clients that open connections and stay silent would
/// otherwise use up all files the system lets this program open.
async fn accept(listener: TcpListener, router: Router, max_connections: usize, stop: CancellationToken) {
    let mut http = Builder::new(TokioExecutor::new());
    http.http1().timer(TokioTimer::new()).header_read_timeout(QUIET);
    // Asks clients that are silent whether they are still there.
    http.http2().timer(TokioTimer::new()).keep_alive_interval(QUIET).enable_connect_protocol();
    let connections = GracefulShutdown::new();
    let places = Arc::new(Semaphore::new(max_connections));
    loop {
        let next = async {
            let place = places.clone().acquire_owned().await;
            (place, listener.accept().await)
        };
        let (place, accepted) = tokio::select! { next = next => next, _ = stop.cancelled() => break };
        let (stream, peer) = match accepted {
            Ok(accepted) => accepted,
            Err(error) => {
                // Usually the client is gone again, or the system allows no more open files.
                tracing::warn!(%error, "cannot accept a connection");
                sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        stream.set_nodelay(true).ok(); // send small answers at once
        let service = TowerToHyperService::new(axum::Extension(ConnectInfo(peer)).layer(router.clone()));
        let connection = http.serve_connection_with_upgrades(TokioIo::new(stream), service).into_owned();
        let connection = connections.watch(connection);
        tokio::spawn(async move {
            let _place = place;
            if let Err(error) = connection.await {
                tracing::trace!(error, "a connection broke");
            }
        });
    }
    drop(listener);
    connections.shutdown().await;
}

async fn shutdown_signal() {
    let ctrl_c = tokio::signal::ctrl_c();
    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).expect("signal handler");
        tokio::select! { _ = ctrl_c => {}, _ = term.recv() => {} }
    }
    #[cfg(not(unix))]
    ctrl_c.await.ok();
}

/// Only text gets smaller. Most files and media are compressed already, and a compressed download
/// loses its length: no progress bar, and no way to resume it. So a response with a
/// `Content-Disposition` header (a file) is sent as it is, even when the file is text.
fn is_text(_: StatusCode, _: Version, headers: &HeaderMap, _: &Extensions) -> bool {
    let kind = headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("");
    let kind = kind.split(';').next().unwrap_or("").trim_end();
    let text = kind.starts_with("text/") || ["json", "xml", "javascript"].iter().any(|end| kind.ends_with(end));
    text && !headers.contains_key(header::CONTENT_DISPOSITION)
}

/// A handler that panics answers like one that fails, instead of dropping the connection.
fn panicked(cause: Box<dyn std::any::Any + Send>) -> Response {
    let text = cause.downcast_ref::<String>().map(String::as_str).or_else(|| cause.downcast_ref::<&str>().copied());
    ApiError::internal(format!("handler panicked: {}", text.unwrap_or("?"))).into_response()
}

/// Gives every error of an API route the body that the OpenAPI document promises. axum refuses a
/// malformed argument with plain text, and time limits, panics and bare status codes have no body.
async fn describe_error(response: Response) -> Response {
    let status = response.status();
    let kind = response.headers().get(header::CONTENT_TYPE).map_or(&b""[..], |v| v.as_bytes());
    if !(status.is_client_error() || status.is_server_error()) || !(kind.is_empty() || kind.starts_with(b"text/plain")) {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    let text = axum::body::to_bytes(body, 64 * 1024).await.unwrap_or_default();
    let error = match String::from_utf8_lossy(&text) {
        text if status == StatusCode::INTERNAL_SERVER_ERROR => ApiError::internal(text),
        text if text.is_empty() => ApiError::new(status, status.canonical_reason().unwrap_or("Request failed")),
        text => ApiError::new(status, text),
    };
    parts.headers.remove(header::CONTENT_TYPE);
    parts.headers.remove(header::CONTENT_LENGTH);
    (parts, axum::Json(error)).into_response()
}

/// Unsafe methods must come from the same origin as the Host they target (CSRF defence).
/// Requests without an Origin header (non-browser clients) pass; browsers always send it on POST.
async fn same_origin(req: Request, next: Next) -> Response {
    if !matches!(*req.method(), Method::GET | Method::HEAD | Method::OPTIONS) {
        let origin = req.headers().get(header::ORIGIN).and_then(|v| v.to_str().ok());
        // HTTP/2 names the host in the address instead of in a `Host` header.
        let host = req.uri().authority().map(|a| a.as_str());
        let host = host.or_else(|| req.headers().get(header::HOST).and_then(|v| v.to_str().ok()));
        if let Some(origin) = origin {
            let origin_host = origin.split("://").nth(1).unwrap_or("");
            if host != Some(origin_host) {
                return ApiError::forbidden("Request origin is not allowed.").into_response();
            }
        }
    }
    next.run(req).await
}

/// Scalar's API reference. The page, its script and its settings all come from this program: the
/// browser that opens it contacts no other server.
#[cfg(feature = "docs")]
fn docs(title: &str) -> Router {
    let settings = serde_json::json!({
        "url": "/api/openapi.json",
        "metaData": { "title": format!("{title} API") },
        "withDefaultFonts": false,
        "showDeveloperTools": "never",
        "telemetry": false,
        "agent": { "disabled": true },
        "mcp": { "disabled": true },
    });
    let page = scalar_api_reference::scalar_html(&settings, Some("/api/docs/scalar.js"));
    let headers = [(header::CONTENT_TYPE, "text/javascript"), (header::CACHE_CONTROL, "public, max-age=86400")];
    Router::new().route("/api/docs", get(move || async move { axum::response::Html(page) })).route(
        "/api/docs/scalar.js",
        get(move || async move { (headers, scalar_api_reference::get_asset("scalar.js").unwrap_or_default()) }),
    )
}
