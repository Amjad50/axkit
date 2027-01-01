# axkit

A small layer over [axum](https://docs.rs/axum). You annotate plain axum handlers, and axkit
registers them, documents them in OpenAPI and serves them, with config, logging, background tasks
and graceful shutdown built in. It is small enough to read in one sitting, and it is meant to be
easy for people and coding agents to use correctly.

```toml
[dependencies]
axkit = "0.2"
serde = { version = "1", features = ["derive"] }
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

```rust,no_run
use axkit::prelude::*;
use serde::{Deserialize, Serialize};

#[derive(Clone)]
struct App {
    greeting: String,
}

#[derive(Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
struct Hello {
    message: String,
}

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
struct Shout {
    /// Upper-case the greeting.
    #[serde(default)]
    loud: bool,
}

/// Says hello. Doc comments become the OpenAPI summary and description.
#[get("/api/hello/{name}")]
async fn hello(State(app): State<App>, Path(name): Path<String>, Query(shout): Query<Shout>) -> ApiResult<Json<Hello>> {
    if name.trim().is_empty() {
        return Err(ApiError::bad_request("Name is required."));
    }
    let message = format!("{}, {name}", app.greeting);
    Ok(Json(Hello { message: if shout.loud { message.to_uppercase() } else { message } }))
}

#[post("/api/echo")]
async fn echo(Json(body): Json<Hello>) -> Json<Hello> {
    Json(body)
}

#[tokio::main]
async fn main() -> Result<(), String> {
    let _logs = axkit::telemetry::init("hello", &Default::default());
    axkit::Server::new("Hello", env!("CARGO_PKG_VERSION"))
        .state(App { greeting: "Hello".into() })
        .serve("127.0.0.1:3000".parse().unwrap())
        .await
}
```

`use axkit::prelude::*;` in every module with routes or API types. It brings in the macros,
`State`, `ApiError`, the common axum extractors, `ToSchema`/`IntoParams` and the `utoipa` crate
that their generated code needs, so you do not add `axum` or `utoipa` yourself. The rest of axum
and utoipa is under `axkit::axum` and `axkit::utoipa` (for example `axkit::axum::Router`).
[`example/`](example) is this program as a crate, built in CI.

Every route marked with `#[get]`, `#[post]`, `#[put]`, `#[patch]` or `#[delete]` anywhere in the
binary is mounted automatically, so there is no router to keep in sync. A second server in the same
program can have just some of them: `.only(&["/api/shared/{id}"])`. Nothing else exists there.

## What you get

| Path                | What                                                                 |
| ------------------- | -------------------------------------------------------------------- |
| your routes         | auto-registered, each request span named `METHOD /route/{param}`    |
| `/api/openapi.json` | OpenAPI 3.1 document of every route                                  |
| `/api/docs`         | interactive API reference ([Scalar](https://scalar.com)), built in      |
| `/healthz`          | always `ok`                                                          |
| `/readyz`           | runs every `.ready(...)` check, 503 with the failing check's name otherwise |

The page at `/api/docs` loads nothing from other servers. It adds about 5 MB to the program; leave it
out with `default-features = false`.

HTTP/1.1 and HTTP/2 are both served, without TLS: put a reverse proxy in front for HTTPS. These
defaults apply to every request:

- a 2 MiB body limit (`.body_limit(bytes)`);
- 10,000 open connections (`.max_connections(number)`), and 150 s for a client that asks nothing;
- 30 s for the handler to answer (`.timeout(duration)`); sending the answer may take longer;
- gzip for text, but not for media, archives or any response with a `Content-Disposition` header;
- `Cache-Control: private, no-store` on API routes;
- a same-origin check on unsafe methods (CSRF defence: if a browser sends an `Origin`, it must
  match `Host`).

## Route macros

The macro reads the handler signature and writes `#[utoipa::path]` for you:

- `Path<T>`, `Query<T>` → parameters. Scalars are named after the `{segments}` of the path; a
  struct must derive `IntoParams`. A list is a `Vec<T>` field with `#[serde(default)]`, sent as
  `?tag=a&tag=b`.
- `Json<T>` → JSON request body, `Form<T>` → url-encoded body, `Multipart` → multipart body.
- Return `Json<T>` / `ApiResult<Json<T>>` → 200 with `T`. `StatusCode` → 204 (return
  `StatusCode::NO_CONTENT`). `()` and anything else (`impl IntoResponse`, `Response`) → 200
  without a body; name the body with `ok = Type`.
- Every route also documents `4XX`/`5XX` with `ApiError`.
- Tag: the first path segment after `/api` (and `/admin`), so `/api/admin/users/{id}` → `users`.
- `body_limit = bytes` sets this route's request body limit (e.g. an upload route above the
  2 MiB server default).
- `timeout = seconds` sets this route's time limit. `timeout = none` is for uploads: they may take
  as long as they need, but a client that sends nothing for the server's time limit is cut off.
- Anything else is passed through to utoipa and overrides inference:
  `#[get("/api/file/{id}", responses((status = 200, content_type = "image/png")))]`.

Response types usually derive `Serialize` and `ToSchema`. A struct used in `Query<T>` derives
`IntoParams` with `#[into_params(parameter_in = Query)]`. In the generated document every field of
a response-only schema is `required`, because serde always writes it (as `null` when it is `None`).
This way generated clients get `T | null` instead of `T | null | undefined`.

## State

`Server::state(value)` makes `State<T>` available to every handler. Call it once for each type you
need. `T` must be `Clone`, so wrap shared data in `Arc`.

## Errors

`ApiError { status, message }` is sent as `{ "message": "..." }` with the status code. Use
`ApiError::bad_request`, `unauthorized`, `forbidden`, `not_found`, `conflict`, or `new(status, msg)`.
`?` converts any other error: extractor rejections (bad JSON, query, path, form or multipart data)
keep their status and message, and everything else is logged and becomes a generic 500, so
internals never reach clients.

Every other error of an API route gets the same body: an argument axum refuses before your handler
runs, a time limit, a bare status code, a panic. So clients can rely on the document. Only an error
body of another type, such as an HTML page, stays as it is.

## Authentication

Enforce authentication in an axum extractor, then implement `axkit::Security` for it. Every route
that takes the extractor as an argument is then documented as requiring it, and the scheme is added
to the document. The "Authorize" button in `/api/docs` uses it.

```rust,ignore
use axkit::utoipa::openapi::security::{Flow, OAuth2, Password, Scopes, SecurityScheme};

impl axkit::Security for Admin {
    const NAME: &'static str = "session";
    fn scheme() -> SecurityScheme {
        SecurityScheme::OAuth2(OAuth2::new([Flow::Password(Password::new("/api/auth/sign-in", Scopes::new()))]))
    }
}
```

`Option<Admin>` arguments are optional, so they are not documented as required.

## Config

```rust,ignore
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Config { http: Http, telemetry: axkit::telemetry::Config }

let config: Config = axkit::config::load("MYAPP", &cli_overrides)?;
```

Layers, from lowest to highest priority:

1. `Default`;
2. environment variables `MYAPP__SECTION__KEY=value` (a `.env` file is loaded first, and real
   variables win over it);
3. `section.key=value` strings, for example from a `--set` flag.

## Background tasks and shutdown

```rust,ignore
server.task("worker", |stop: axkit::CancellationToken| async move {
    stop.cancelled().await;
    Ok::<_, String>(())
})
```

A task must return when its token is cancelled. When any task ends, with or without an error, the
whole server shuts down. On Ctrl-C or SIGTERM the server stops accepting connections, cancels the
token and gives open connections and tasks 10 s together to finish (`.shutdown_timeout(duration)`;
Docker needs a longer `stop_grace_period` then). Handlers can take `Extension<CancellationToken>` to
save the position of an upload, or to end a long-lived response (server-sent events, streams), at
that point.

## Logs and telemetry

`telemetry::init(service, &config)` writes `pretty` or `json` logs. `RUST_LOG` overrides
`config.filter`. With the `otel` feature enabled and `OTEL_EXPORTER_OTLP_ENDPOINT` set, spans and
metrics are also exported over OTLP/gRPC, and `axkit::meter(name)` gives you a metrics meter. Keep
the returned guard alive until exit.

## Tests

`Server::into_router()` gives you the assembled `axum::Router` without binding a port, so you can
drive it with `tower::ServiceExt::oneshot`. `axkit::openapi(title, version)` returns the document,
for example to write `openapi.json` for a client generator.

`Server::check_responses()`, with the `check` feature in your dev-dependencies, makes your tests
compare every answer with the document, and panics when they differ. Switch it on in the function
that builds the server for your tests. It is worth it: utoipa does not know every serde attribute.
With `rename_all_fields`, for example, the document says `changed_at` while the server sends
`changedAt`. (`#[serde(rename_all = "camelCase")]` on each variant works in both.)

## License

MIT
