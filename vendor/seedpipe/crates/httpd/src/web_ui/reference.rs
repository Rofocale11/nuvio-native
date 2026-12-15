//! `/ui/api`, which moved to the API docs page (`/api/docs`, feature
//! `api-docs`), and the OpenAPI document for signed-in browsers.

use axum::{
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Redirect, Response},
};

/// The API reference is the standalone `/api/docs` page now; without the
/// `api-docs` feature there is none.
pub(super) async fn moved() -> Response {
    if cfg!(feature = "api-docs") {
        Redirect::to("/api/docs").into_response()
    } else {
        StatusCode::NOT_FOUND.into_response()
    }
}

pub(super) async fn specification(method: axum::http::Method, headers: HeaderMap) -> Response {
    let mut response =
        crate::precompressed::OPENAPI_YAML.respond(&method, &headers, false, "no-store");
    response.headers_mut().insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_static("attachment; filename=seedpipe-openapi.yaml"),
    );
    response
}
