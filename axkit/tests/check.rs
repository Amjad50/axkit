//! `Server::check_responses`: answers that fit the OpenAPI document pass, all others panic.

use std::collections::HashMap;

use axkit::prelude::*;
use axum::body::Body;
use axum::http::Request;
use serde::Serialize;
use tower::ServiceExt;

#[derive(Serialize, ToSchema)]
struct Item {
    name: String,
    size: Option<u64>,
    owner: Option<Owner>,
    labels: HashMap<String, Owner>,
    anything: serde_json::Value,
    state: Progress,
    shape: Shape,
    #[serde(flatten)]
    dates: Dates,
}

#[derive(Serialize, ToSchema)]
struct Owner {
    id: u32,
}

#[derive(Serialize, ToSchema)]
struct Dates {
    #[schema(format = DateTime)]
    created: String,
}

#[derive(Serialize, ToSchema)]
#[serde(tag = "kind", rename_all = "camelCase")]
enum Progress {
    Ready,
    InUse { by: Owner },
    Moved(Owner),
}

/// Both variants fit a circle with a colour.
#[derive(Serialize, ToSchema)]
#[serde(untagged)]
enum Shape {
    Circle { radius: u32 },
    Coloured { radius: u32, colour: String },
}

fn item(state: Progress, shape: Shape, created: &str) -> Item {
    Item {
        name: "a".into(),
        size: None,
        owner: Some(Owner { id: 1 }),
        labels: HashMap::from([("x".into(), Owner { id: 2 })]),
        anything: serde_json::json!({ "free": [1, { "form": null }] }),
        state,
        shape,
        dates: Dates { created: created.into() },
    }
}

#[get("/api/good")]
async fn good() -> Json<Vec<Item>> {
    let date = "2026-12-25T09:00:00Z";
    Json(vec![
        item(Progress::Ready, Shape::Circle { radius: 1 }, date),
        item(Progress::InUse { by: Owner { id: 3 } }, Shape::Coloured { radius: 1, colour: "red".into() }, date),
        item(Progress::Moved(Owner { id: 3 }), Shape::Circle { radius: 1 }, date),
    ])
}

#[get("/api/wrong/date")]
async fn wrong_date() -> Json<Item> {
    Json(item(Progress::Ready, Shape::Circle { radius: 1 }, "2026-12-25 09:00:00 +00:00:00"))
}

/// utoipa does not know `rename_all_fields`: it describes `changed_at`, serde sends `changedAt`.
#[derive(Serialize, ToSchema)]
#[serde(tag = "kind", rename_all_fields = "camelCase")]
enum Change {
    Renamed { changed_at: u32 },
}

#[get("/api/wrong/name")]
async fn wrong_name() -> Json<Change> {
    Json(Change::Renamed { changed_at: 1 })
}

#[derive(Serialize, ToSchema)]
struct Account {
    name: String,
    #[schema(ignore)]
    password: String,
}

#[get("/api/wrong/extra")]
async fn wrong_extra() -> Json<Vec<Account>> {
    Json(vec![Account { name: "ana".into(), password: "x".into() }])
}

#[derive(Serialize, ToSchema)]
struct Sparse {
    #[serde(skip_serializing_if = "Option::is_none")]
    size: Option<u32>,
}

#[get("/api/wrong/missing")]
async fn wrong_missing() -> Json<Sparse> {
    Json(Sparse { size: None })
}

#[get("/api/wrong/status")]
async fn wrong_status() -> StatusCode {
    StatusCode::ACCEPTED
}

#[get("/api/wrong/type")]
async fn wrong_type() -> &'static str {
    "text"
}

#[get("/api/file/{*path}", responses((status = 200, content_type = "image/*")))]
async fn file(Path(path): Path<String>) -> impl IntoResponse {
    ([("content-type", if path.ends_with(".png") { "image/png" } else { "video/mp4" })], "bytes")
}

/// Compressed by the handler itself, so the check cannot read it.
#[get("/api/compressed", responses((status = 200, body = Owner)))]
async fn compressed() -> impl IntoResponse {
    ([("content-type", "application/json"), ("content-encoding", "gzip")], "\u{1f}bytes")
}

#[get("/api/missing")]
async fn missing() -> ApiResult<Json<Owner>> {
    Err(ApiError::not_found("No such owner."))
}

/// The panic of a request, or the status and body of its answer.
async fn ask(method: &str, uri: &str) -> Result<(StatusCode, String), String> {
    let router = axkit::Server::new("Test", "1").check_responses().into_router();
    let request = Request::builder().method(method).uri(uri).body(Body::empty()).unwrap();
    let response = tokio::spawn(router.oneshot(request)).await.map_err(|e| *e.into_panic().downcast::<String>().unwrap())?.unwrap();
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
    Ok((status, String::from_utf8(body.to_vec()).unwrap()))
}

#[tokio::test]
async fn right_answers_pass_unchanged() {
    let (status, body) = ask("GET", "/api/good").await.unwrap();
    assert_eq!(status, StatusCode::OK);
    assert!(body.starts_with(r#"[{"name":"a","size":null"#), "{body}");
    assert_eq!(ask("GET", "/api/missing").await.unwrap().0, StatusCode::NOT_FOUND);
    assert_eq!(ask("GET", "/api/file/a/b.png").await.unwrap().1, "bytes");
    assert_eq!(ask("GET", "/api/compressed").await.unwrap().1, "\u{1f}bytes");
    assert_eq!(ask("POST", "/api/good").await.unwrap().0, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(ask("HEAD", "/api/good").await.unwrap().0, StatusCode::OK);
    assert_eq!(ask("GET", "/healthz").await.unwrap().1, "ok");
    assert_eq!(ask("GET", "/nowhere").await.unwrap().0, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn wrong_answers_panic() {
    for (uri, texts) in [
        ("/api/wrong/name", &["GET /api/wrong/name answered 200", "changedAt"][..]),
        ("/api/wrong/extra", &["at \"/0\"", "password"]),
        ("/api/wrong/date", &["at \"/created\"", "date-time"]),
        ("/api/wrong/missing", &["\"size\" is a required property"]),
        ("/api/wrong/status", &["answered 202, but the document does not have that status"]),
        ("/api/wrong/type", &["does not have a body of type \"text/plain\""]),
        ("/api/file/a.mp4", &["does not have a body of type \"video/mp4\""]),
    ] {
        let panic = ask("GET", uri).await.expect_err(uri);
        assert!(texts.iter().all(|text| panic.contains(text)), "{uri}: {panic}");
    }
}
