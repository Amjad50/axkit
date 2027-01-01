use std::time::Duration;

use axkit::{ApiError, ApiResult, CancellationToken, Server, State, get, prelude};
use axum::Json;
use axum::body::Body;
use axum::extract::{Extension, FromRequestParts, Path};
use axum::http::request::Parts;
use axum::http::{Request, StatusCode, Version};
use axum::response::{IntoResponse, Response};
use futures_util::StreamExt;
use hyper_util::client::legacy::Client;
use hyper_util::rt::TokioExecutor;
use serde::Deserialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{Instant, sleep};
use tower::ServiceExt;
use utoipa::openapi::security::{HttpAuthScheme, HttpBuilder, SecurityScheme};
use utoipa::{IntoParams, ToSchema};

struct User;

impl<S: Send + Sync> FromRequestParts<S> for User {
    type Rejection = ApiError;
    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Self::Rejection> {
        parts.headers.contains_key("authorization").then_some(User).ok_or_else(|| ApiError::unauthorized("Sign in."))
    }
}

impl axkit::Security for User {
    const NAME: &'static str = "bearer";
    fn scheme() -> SecurityScheme {
        SecurityScheme::Http(HttpBuilder::new().scheme(HttpAuthScheme::Bearer).build())
    }
}

#[get("/api/greet/{name}")]
async fn greet(State(prefix): State<&'static str>, Path(name): Path<String>) -> ApiResult<Json<String>> {
    Ok(Json(format!("{prefix} {name}")))
}

#[axkit::post("/api/upload", body_limit = 8)]
async fn upload(body: String) -> String {
    body
}

#[derive(Debug, Deserialize, IntoParams, ToSchema)]
#[into_params(parameter_in = Query)]
struct Filter {
    /// Only files with one of these tags.
    #[serde(default)]
    tag: Vec<String>,
    page: Option<u32>,
}

#[get("/api/list")]
async fn list(prelude::Query(filter): prelude::Query<Filter>) -> String {
    format!("{:?} {:?}", filter.tag, filter.page)
}

#[axkit::post("/api/list")]
async fn list_form(prelude::Form(filter): prelude::Form<Filter>) -> String {
    format!("{:?} {:?}", filter.tag, filter.page)
}

/// Waits for the whole body, however slowly it arrives.
#[axkit::post("/api/slow/default")]
async fn slow_default(body: String) -> String {
    body
}

#[axkit::post("/api/slow/longer", timeout = 60)]
async fn slow_longer(body: String) -> String {
    body
}

#[axkit::post("/api/slow/upload", timeout = none)]
async fn slow_upload(body: String) -> String {
    body
}

/// Counts what arrives. When the server stops, it takes a moment to save the count.
#[axkit::post("/api/slow/saved", timeout = none)]
async fn slow_saved(Extension(stop): Extension<CancellationToken>, body: Body) -> String {
    let mut body = body.into_data_stream();
    let mut count = 0;
    while let Some(Some(Ok(piece))) = stop.run_until_cancelled(body.next()).await {
        count += piece.len();
    }
    sleep(Duration::from_millis(300)).await;
    format!("saved {count}")
}

#[derive(Deserialize, ToSchema)]
struct Size {
    bytes: u32,
}

#[axkit::post("/api/size")]
async fn size(Json(size): Json<Size>) -> String {
    size.bytes.to_string()
}

#[get("/api/broken/{how}")]
async fn broken(Path(how): Path<String>, never_added: Option<Extension<u8>>) -> Result<StatusCode, Response> {
    match how.as_str() {
        "panic" => panic!("secret"),
        "text" => Err((StatusCode::INTERNAL_SERVER_ERROR, "secret").into_response()),
        "status" => Err(StatusCode::NOT_FOUND.into_response()),
        "page" => Err((StatusCode::GONE, axum::response::Html("<p>gone</p>")).into_response()),
        _ => Ok(never_added.map_or(StatusCode::NO_CONTENT, |_| StatusCode::OK)),
    }
}

#[get("/api/private")]
async fn private(_: User) -> StatusCode {
    StatusCode::NO_CONTENT
}

async fn post(router: &axum::Router, uri: &str, body: &str) -> StatusCode {
    router.clone().oneshot(Request::post(uri).body(Body::from(body.to_string())).unwrap()).await.unwrap().status()
}

/// A body of `pieces` single letters, with a pause before each.
async fn post_slowly(router: &axum::Router, uri: &str, pieces: usize, pause: Duration) -> StatusCode {
    let body = futures_util::stream::unfold(0, move |sent| async move {
        sleep(pause).await;
        (sent < pieces).then_some((Ok::<_, std::io::Error>("x"), sent + 1))
    });
    router.clone().oneshot(Request::post(uri).body(Body::from_stream(body)).unwrap()).await.unwrap().status()
}

async fn call(router: &axum::Router, uri: &str, auth: bool) -> (StatusCode, String) {
    let mut request = Request::get(uri);
    if auth {
        request = request.header("authorization", "Bearer x");
    }
    send(router, request.body(Body::empty()).unwrap()).await
}

async fn send(router: &axum::Router, request: Request<Body>) -> (StatusCode, String) {
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, String::from_utf8(body.to_vec()).unwrap())
}

#[tokio::test]
async fn routes_state_security_and_openapi() {
    let router = Server::new("Test", "1").state("hi").into_router();
    assert_eq!(call(&router, "/api/greet/ana", false).await, (StatusCode::OK, "\"hi ana\"".into()));
    assert_eq!(call(&router, "/api/private", false).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(call(&router, "/api/private", true).await.0, StatusCode::NO_CONTENT);

    assert_eq!(post(&router, "/api/upload", "12345678").await, StatusCode::OK);
    assert_eq!(post(&router, "/api/upload", "123456789").await, StatusCode::PAYLOAD_TOO_LARGE);

    let spec = axkit::openapi("Test", "1");
    assert_eq!(spec["paths"]["/api/greet/{name}"]["get"]["parameters"][0]["name"], "name");
    assert_eq!(spec["paths"]["/api/private"]["get"]["security"][0]["bearer"], serde_json::json!([]));
    assert!(spec["paths"]["/api/greet/{name}"]["get"].get("security").is_none());
    assert_eq!(spec["components"]["securitySchemes"]["bearer"]["scheme"], "bearer");
}

#[tokio::test(start_paused = true)]
async fn time_limits() {
    let seconds = Duration::from_secs;
    let router = Server::new("Test", "1").state("hi").into_router();
    // 40 seconds in total, a piece every 10 seconds.
    assert_eq!(post_slowly(&router, "/api/slow/default", 4, seconds(10)).await, StatusCode::REQUEST_TIMEOUT);
    assert_eq!(post_slowly(&router, "/api/slow/longer", 4, seconds(10)).await, StatusCode::OK);
    // Without a limit an hour is fine, but not a client that sends nothing for 30 seconds.
    assert_eq!(post_slowly(&router, "/api/slow/upload", 360, seconds(10)).await, StatusCode::OK);
    assert_eq!(post_slowly(&router, "/api/slow/upload", 2, seconds(31)).await, StatusCode::BAD_REQUEST);

    let router = Server::new("Test", "1").state("hi").timeout(seconds(5)).into_router();
    assert_eq!(post_slowly(&router, "/api/slow/default", 1, seconds(6)).await, StatusCode::REQUEST_TIMEOUT);
    assert_eq!(post_slowly(&router, "/api/slow/longer", 1, seconds(6)).await, StatusCode::OK);
}

#[tokio::test]
async fn only_text_is_compressed() {
    let file = |kind: &'static str| axum::routing::get(move || async move { ([("content-type", kind)], "x".repeat(1000)) });
    let download = [("content-type", "text/plain"), ("content-disposition", "attachment; filename=\"a.txt\"")];
    let router = Server::new("Test", "1").router(
        axum::Router::new()
            .route("/json", file("application/json"))
            .route("/page", file("text/html; charset=utf-8"))
            .route("/drawing", file("image/svg+xml"))
            .route("/script", file("text/javascript"))
            .route("/video", file("video/mp4"))
            .route("/photo", file("image/jpeg"))
            .route("/zip", file("application/zip"))
            .route("/word", file("application/vnd.openxmlformats-officedocument.wordprocessingml.document"))
            .route("/unknown", file("application/octet-stream"))
            .route("/events", file("text/event-stream"))
            .route("/download", axum::routing::get(move || async move { (download, "x".repeat(1000)) })),
    );
    let router = router.into_router();
    for (uri, compressed) in [
        ("/json", true),
        ("/page", true),
        ("/drawing", true),
        ("/script", true),
        ("/video", false),
        ("/photo", false),
        ("/zip", false),
        ("/word", false),
        ("/unknown", false),
        ("/events", false),
        ("/download", false),
    ] {
        let request = Request::get(uri).header("accept-encoding", "gzip").body(Body::empty()).unwrap();
        let headers = router.clone().oneshot(request).await.unwrap().headers().clone();
        assert_eq!(headers.contains_key("content-encoding"), compressed, "{uri}");
        assert_eq!(headers.contains_key("content-length"), !compressed, "{uri}");
    }
}

async fn ends_after(time: Duration) -> Result<(), String> {
    sleep(time).await;
    Ok(())
}

/// Runs the server on a free port and starts an upload that never ends.
async fn with_open_upload(server: Server) -> (tokio::task::JoinHandle<Result<(), String>>, TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut client = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
    client.write_all(b"POST /api/slow/saved HTTP/1.1\r\nhost: x\r\ncontent-length: 1000\r\n\r\nabc").await.unwrap();
    (tokio::spawn(server.serve_on(listener)), client)
}

#[tokio::test]
async fn shutdown_lets_an_upload_save_its_position() {
    let server = Server::new("Test", "1").state("hi").task("stop", |_| ends_after(Duration::from_millis(100)));
    let (server, mut client) = with_open_upload(server).await;
    let mut answer = String::new();
    client.read_to_string(&mut answer).await.unwrap();
    assert!(answer.starts_with("HTTP/1.1 200") && answer.ends_with("saved 3"), "{answer}");
    assert_eq!(server.await.unwrap(), Ok(()));
}

#[tokio::test]
async fn shutdown_has_one_time_limit_and_reports_a_failed_task() {
    let server = Server::new("Test", "1")
        .state("hi")
        .shutdown_timeout(Duration::from_millis(100))
        .task("broken", |_| async { Err::<(), _>("no disk") })
        .task("stuck", |_| ends_after(Duration::from_secs(60)));
    let started = Instant::now();
    let (server, _client) = with_open_upload(server).await;
    assert_eq!(server.await.unwrap(), Err("broken: no disk".into()));
    assert!(started.elapsed() < Duration::from_millis(250), "{:?}", started.elapsed());
}

#[tokio::test]
async fn a_task_that_panics_stops_the_server() {
    let server = Server::new("Test", "1").state("hi").shutdown_timeout(Duration::from_millis(100));
    let server = server.task("broken", |_| async { if true { panic!("boom") } else { Ok::<_, String>(()) } });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let failure = server.serve_on(listener).await.unwrap_err();
    assert!(failure.contains("boom"), "{failure}");
}

#[tokio::test(start_paused = true)]
async fn silent_connections_are_closed_and_cannot_block_others() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = Server::new("test", "0").state("hello").max_connections(3).serve_on(listener);
    let _server = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(server));
    let start = Instant::now();
    // Nothing at all, half a request, and the start of an HTTP/2 connection.
    let mut silent = vec![];
    for text in ["", "GET /healthz HT", "PRI * HTTP"] {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        stream.write_all(text.as_bytes()).await.unwrap();
        silent.push(stream);
    }
    let mut next = TcpStream::connect(addr).await.unwrap();
    next.write_all(b"GET /healthz HTTP/1.1\r\nhost: x\r\n\r\n").await.unwrap();
    let mut answer = [0; 15];
    next.read_exact(&mut answer).await.unwrap();
    assert_eq!(&answer, b"HTTP/1.1 200 OK");
    let waited = start.elapsed();
    assert!(waited > Duration::from_secs(120) && waited < Duration::from_secs(200), "{waited:?}");
    for mut stream in silent {
        stream.read_to_end(&mut vec![]).await.ok();
    }
}

#[tokio::test]
async fn http2_with_the_same_origin_check() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host = listener.local_addr().unwrap();
    tokio::spawn(Server::new("Test", "1").state("hi").serve_on(listener));
    for http2 in [true, false] {
        let client = Client::builder(TokioExecutor::new()).http2_only(http2).build_http::<Body>();
        for (origin, status) in [(host.to_string(), StatusCode::OK), ("evil.example".into(), StatusCode::FORBIDDEN)] {
            let request = Request::post(format!("http://{host}/api/slow/default")).header("origin", format!("http://{origin}"));
            let response = client.request(request.body(Body::from("x")).unwrap()).await.unwrap();
            assert_eq!(response.version(), if http2 { Version::HTTP_2 } else { Version::HTTP_11 });
            assert_eq!(response.status(), status, "http2: {http2}, origin: {origin}");
        }
    }
}

#[tokio::test]
async fn lists_in_addresses_and_forms() {
    let router = Server::new("Test", "1").state("hi").into_router();
    for (query, expected) in [("", "[] None"), ("tag=a", "[\"a\"] None"), ("tag=a&page=2&tag=b%20c", "[\"a\", \"b c\"] Some(2)")] {
        assert_eq!(call(&router, &format!("/api/list?{query}"), false).await, (StatusCode::OK, expected.into()));
        let form = Request::post("/api/list").header("content-type", "application/x-www-form-urlencoded").body(Body::from(query));
        assert_eq!(send(&router, form.unwrap()).await, (StatusCode::OK, expected.into()));
    }
    assert_eq!(call(&router, "/api/list?page=x", false).await.0, StatusCode::BAD_REQUEST);

    // The document describes the same: repeated names, and nothing required.
    let spec = axkit::openapi("Test", "1");
    let tag = &spec["paths"]["/api/list"]["get"]["parameters"][0];
    assert_eq!((&tag["name"], &tag["schema"]["type"], &tag["required"]), (&"tag".into(), &"array".into(), &false.into()));
    assert!(tag.get("style").is_none() && tag.get("explode").is_none());
}

#[tokio::test]
async fn every_error_has_the_described_body() {
    let router = Server::new("Test", "1").state("hi").body_limit(100).into_router();
    let size = |body: String| Request::post("/api/size").header("content-type", "application/json").body(Body::from(body)).unwrap();
    let broken = |how| Request::get(format!("/api/broken/{how}")).body(Body::empty()).unwrap();
    let hidden = "Something went wrong. Please try again.";
    for (request, status, message) in [
        (size(r#"{"bytes":"x"}"#.into()), 422, "Failed to deserialize the JSON body into the target type: bytes: invalid type"),
        (size("{".into()), 400, "Failed to parse the request body as JSON"),
        (size("1".repeat(101)), 413, "Failed to buffer the request body: length limit exceeded"),
        (Request::post("/api/size").body(Body::from("{}")).unwrap(), 415, "Expected request with `Content-Type: application/json`"),
        (Request::get("/api/size").body(Body::empty()).unwrap(), 405, "Method Not Allowed"),
        (Request::get("/api/list?page=x").body(Body::empty()).unwrap(), 400, "Failed to deserialize query string"),
        (broken("status"), 404, "Not Found"),
        (broken("panic"), 500, hidden),
        (broken("text"), 500, hidden),
    ] {
        let uri = request.uri().clone();
        let response = router.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), status, "{uri}");
        assert_eq!(response.headers()["content-type"], "application/json", "{uri}");
        let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(body["message"].as_str().unwrap().starts_with(message), "{uri}: {body}");
    }
    // Other bodies, and everything that is not an error, stay as they are.
    assert_eq!(call(&router, "/nowhere", false).await, (StatusCode::NOT_FOUND, "".into()));
    assert_eq!(send(&router, broken("page")).await, (StatusCode::GONE, "<p>gone</p>".into()));
    assert_eq!(send(&router, broken("not")).await, (StatusCode::NO_CONTENT, "".into()));
}

#[tokio::test]
async fn a_layer_sees_every_answer() {
    async fn look(answer: Response) -> Response {
        let (mut parts, body) = answer.into_parts();
        let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
        parts.headers.insert("seen", body.len().into());
        (parts, body).into_response()
    }
    let own = axum::Router::new().route("/own", axum::routing::get(|| async { "own" }));
    let router = Server::new("Test", "1").state("hi").router(own).layer(|routes| routes.layer(axum::middleware::map_response(look)));
    let router = router.into_router();
    for uri in ["/own", "/healthz", "/api/broken/status", "/nowhere"] {
        let response = router.clone().oneshot(Request::get(uri).body(Body::empty()).unwrap()).await.unwrap();
        let seen: usize = response.headers()["seen"].to_str().unwrap().parse().unwrap();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert_eq!(seen, body.len(), "{uri}");
    }
}

#[cfg(feature = "docs")]
#[tokio::test]
async fn the_docs_page_comes_from_this_program() {
    let router = Server::new("Test", "1").into_router();
    let (status, page) = call(&router, "/api/docs", false).await;
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains(r#"<script src="/api/docs/scalar.js">"#) && !page.contains("https://"), "{page}");
    let (status, script) = call(&router, "/api/docs/scalar.js", false).await;
    assert!(status == StatusCode::OK && script.contains("createApiReference"));
}

#[tokio::test]
async fn a_dropped_server_stops_listening() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let serving = Server::new("Test", "1").state("hi").serve_on(listener);
    assert!(tokio::time::timeout(Duration::from_millis(100), serving).await.is_err());
    sleep(Duration::from_millis(50)).await;
    assert!(TcpStream::connect(address).await.is_err());
}

#[tokio::test]
async fn a_second_server_has_only_the_routes_it_names() {
    let own = || axum::Router::new().route("/own", axum::routing::get(|| async { "own" }));
    let all = Server::new("Test", "1").state("hi").router(own()).into_router();
    let some = Server::new("Test", "1").state("hi").router(own()).only(&["/api/greet/{name}"]).into_router();
    for path in ["/api/greet/sam", "/own"] {
        assert_eq!(call(&all, path, false).await, call(&some, path, false).await, "{path}");
    }
    for path in ["/api/list", "/api/private", "/api/openapi.json", "/healthz", "/readyz"] {
        assert_ne!(call(&all, path, true).await.0, StatusCode::NOT_FOUND, "{path}");
        assert_eq!(call(&some, path, true).await.0, StatusCode::NOT_FOUND, "{path}");
    }
}

#[test]
#[should_panic(expected = "no route has the path /api/gret/{name}")]
fn a_second_server_notices_a_typing_mistake() {
    let _ = Server::new("Test", "1").only(&["/api/greet/{name}", "/api/gret/{name}"]).into_router();
}
