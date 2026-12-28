//! Compares real answers with the OpenAPI document. utoipa does not know every serde attribute
//! (`rename_all_fields`, `with`, ...), so the document can be wrong while everything still builds.

use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{MatchedPath, Request};
use axum::http::{Method, StatusCode, header};
use axum::middleware::{Next, from_fn};
use axum::response::Response;
use serde_json::{Value, json};

/// Panics when an answer of `api` is not what `document` says.
pub(crate) fn layer(api: Router, document: &Value) -> Router {
    let mut document = document.clone();
    if let Some(Value::Object(schemas)) = document.pointer_mut("/components/schemas") {
        schemas.values_mut().for_each(strict);
    }
    let document = Arc::new(document);
    api.layer(from_fn(move |path: MatchedPath, request: Request, next: Next| {
        let document = document.clone();
        async move {
            let method = request.method().clone();
            let (parts, mut body) = next.run(request).await.into_parts();
            let kind = parts.headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("");
            let kind = kind.split(';').next().unwrap_or("").trim_end();
            let mut json = None;
            // A compressed body is not JSON yet. Its status and type still count.
            if kind.ends_with("json") && !parts.headers.contains_key(header::CONTENT_ENCODING) {
                let bytes = to_bytes(body, usize::MAX).await.expect("the whole answer");
                json = Some(serde_json::from_slice(&bytes).expect("valid JSON"));
                body = Body::from(bytes);
            }
            if let Err(problem) = compare(&document, &method, path.as_str(), parts.status, kind, json) {
                panic!("{method} {} answered {}, but {problem}", path.as_str(), parts.status.as_u16());
            }
            Response::from_parts(parts, body)
        }
    }))
}

fn compare(document: &Value, method: &Method, path: &str, status: StatusCode, kind: &str, json: Option<Value>) -> Result<(), String> {
    if matches!(*method, Method::HEAD | Method::OPTIONS) || status == StatusCode::METHOD_NOT_ALLOWED {
        return Ok(());
    }
    let responses = &document["paths"][path][method.as_str().to_lowercase()]["responses"];
    let range = format!("{}XX", status.as_u16() / 100);
    let response = [status.as_str(), &range, "default"].into_iter().find_map(|key| responses.get(key));
    let content = response.ok_or("the document does not have that status")?.get("content").and_then(Value::as_object);
    let fits = |key: &str| key == kind || key == "*/*" || key.strip_suffix('*').is_some_and(|start| kind.starts_with(start));
    let schema = match content.and_then(|c| c.iter().find(|(key, _)| fits(key))) {
        Some((_, media)) => media.get("schema"),
        None if kind.is_empty() && content.is_none() => None,
        None => return Err(format!("the document does not have a body of type {kind:?}")),
    };
    let (Some(json), Some(schema)) = (json, schema) else { return Ok(()) };

    let mut schema = schema.clone();
    sealed(&mut schema);
    let whole = json!({ "allOf": [schema], "components": document["components"] });
    let validator = jsonschema::draft202012::options().should_validate_formats(true).build(&whole).map_err(|e| e.to_string())?;
    let problems: Vec<_> = validator.iter_errors(&json).map(|e| format!("\n- at \"{}\": {e}", e.instance_path())).collect();
    if problems.is_empty() { Ok(()) } else { Err(format!("the body is not what the document says:{}", problems.concat())) }
}

/// Makes a schema refuse the fields it does not describe, at every level.
fn strict(schema: &mut Value) {
    let Some(map) = schema.as_object_mut() else { return };
    // `oneOf` also fails when two variants fit, which does not make the answer wrong.
    if let Some(variants) = map.remove("oneOf") {
        map.insert("anyOf".into(), variants);
    }
    // Without any of these the schema is for free-form JSON.
    if !["$ref", "properties", "allOf", "anyOf", "additionalProperties"].iter().any(|key| map.contains_key(*key)) {
        map.insert("additionalProperties".into(), true.into());
    }
    for (key, value) in map.iter_mut() {
        match (key.as_str(), value) {
            ("allOf" | "anyOf", Value::Array(parts)) => parts.iter_mut().for_each(strict),
            ("properties", Value::Object(fields)) => fields.values_mut().for_each(sealed),
            ("prefixItems", Value::Array(items)) => items.iter_mut().for_each(sealed),
            ("items" | "additionalProperties", value) => sealed(value),
            _ => {}
        }
    }
}

/// `strict` for a schema that describes a whole value. The parts of an `allOf` do not: each one
/// has only some of the fields.
fn sealed(schema: &mut Value) {
    strict(schema);
    if let Some(map) = schema.as_object_mut() {
        map.insert("unevaluatedProperties".into(), false.into());
    }
}
