use axum::body::Body;
use axum::extract::State;
use axum::http::header::CONTENT_TYPE;
use axum::http::{HeaderValue, StatusCode};
use axum::response::Response;

use crate::GatewayState;

const INDEX_HTML: &str = include_str!("../web/index.html");
const APP_JS: &str = include_str!("../web/app.js");
const STYLES_CSS: &str = include_str!("../web/styles.css");

pub(crate) async fn index(State(state): State<GatewayState>) -> Response {
    if !state.inner.config.web.enabled {
        return not_found();
    }
    text_response(INDEX_HTML, "text/html; charset=utf-8")
}

pub(crate) async fn app_js(State(state): State<GatewayState>) -> Response {
    if !state.inner.config.web.enabled {
        return not_found();
    }
    text_response(APP_JS, "text/javascript; charset=utf-8")
}

pub(crate) async fn styles_css(State(state): State<GatewayState>) -> Response {
    if !state.inner.config.web.enabled {
        return not_found();
    }
    text_response(STYLES_CSS, "text/css; charset=utf-8")
}

fn text_response(body: &str, content_type: &'static str) -> Response {
    let mut response = Response::new(Body::from(body.to_owned()));
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
    response
}

fn not_found() -> Response {
    Response::builder()
        .status(StatusCode::NOT_FOUND)
        .header(CONTENT_TYPE, "text/plain; charset=utf-8")
        .body(Body::from("Web UI is disabled."))
        .expect("static web response is valid")
}
