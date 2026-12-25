use std::time::Duration;

use axkit::{ApiError, ApiResult, State, get};
use axum::Json;
use axum::body::Body;
use axum::extract::{FromRequestParts, Path};
use axum::http::request::Parts;
use axum::http::{Request, StatusCode};
use tower::ServiceExt;
use utoipa::openapi::security::{HttpAuthScheme, HttpBuilder, SecurityScheme};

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
        tokio::time::sleep(pause).await;
        (sent < pieces).then_some((Ok::<_, std::io::Error>("x"), sent + 1))
    });
    router.clone().oneshot(Request::post(uri).body(Body::from_stream(body)).unwrap()).await.unwrap().status()
}

async fn call(router: &axum::Router, uri: &str, auth: bool) -> (StatusCode, String) {
    let mut request = Request::get(uri);
    if auth {
        request = request.header("authorization", "Bearer x");
    }
    let response = router.clone().oneshot(request.body(Body::empty()).unwrap()).await.unwrap();
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, String::from_utf8(body.to_vec()).unwrap())
}

#[tokio::test]
async fn routes_state_security_and_openapi() {
    let router = axkit::Server::new("Test", "1").state("hi").into_router();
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
    let router = axkit::Server::new("Test", "1").state("hi").into_router();
    // 40 seconds in total, a piece every 10 seconds.
    assert_eq!(post_slowly(&router, "/api/slow/default", 4, seconds(10)).await, StatusCode::REQUEST_TIMEOUT);
    assert_eq!(post_slowly(&router, "/api/slow/longer", 4, seconds(10)).await, StatusCode::OK);
    // Without a limit an hour is fine, but not a client that sends nothing for 30 seconds.
    assert_eq!(post_slowly(&router, "/api/slow/upload", 360, seconds(10)).await, StatusCode::OK);
    assert_eq!(post_slowly(&router, "/api/slow/upload", 2, seconds(31)).await, StatusCode::BAD_REQUEST);

    let router = axkit::Server::new("Test", "1").state("hi").timeout(seconds(5)).into_router();
    assert_eq!(post_slowly(&router, "/api/slow/default", 1, seconds(6)).await, StatusCode::REQUEST_TIMEOUT);
    assert_eq!(post_slowly(&router, "/api/slow/longer", 1, seconds(6)).await, StatusCode::OK);
}

#[tokio::test]
async fn only_text_is_compressed() {
    let file = |kind: &'static str| axum::routing::get(move || async move { ([("content-type", kind)], "x".repeat(1000)) });
    let download = [("content-type", "text/plain"), ("content-disposition", "attachment; filename=\"a.txt\"")];
    let router = axkit::Server::new("Test", "1").router(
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
