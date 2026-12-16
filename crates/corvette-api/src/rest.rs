//! Camera-scoped REST handlers. Mutations are mounted separately under Manage.
use crate::catalog::{Catalog, VERSION};
use axum::{
    Extension, Json, Router,
    extract::{Path, Query, rejection::QueryRejection},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use corvette_domain::CameraId;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{num::NonZeroU16, sync::Arc};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct NoParams {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EventParams {
    #[serde(alias = "camera")]
    cameras: Option<String>,
    #[serde(rename = "limit")]
    _limit: Option<NonZeroU16>,
}

type View = Extension<Arc<Catalog>>;

pub(crate) fn routes<S: Clone + Send + Sync + 'static>() -> Router<S> {
    Router::new()
        .route("/api/version", get(version))
        .route(
            "/api/config",
            get(|_: Query<NoParams>, Extension(view): View| async move { Json(view.config()) }),
        )
        .route(
            "/api/stats",
            get(|_: Query<NoParams>, Extension(view): View| async move { Json(view.stats()) }),
        )
        .route("/api/events", get(events))
        .route("/api/{camera}/recordings", get(recordings))
}

async fn version(_: Query<NoParams>, headers: HeaderMap) -> Response {
    if headers
        .get(header::ACCEPT)
        .is_some_and(|v| v == "text/plain")
    {
        VERSION.into_response()
    } else {
        Json(VERSION).into_response()
    }
}

async fn events(
    Extension(view): View,
    params: Result<Query<EventParams>, QueryRejection>,
) -> Result<Json<Value>, StatusCode> {
    let Query(params) = params.map_err(|_| StatusCode::BAD_REQUEST)?;
    if let Some(ids) = params.cameras
        && ids != "all"
    {
        for id in ids.split(',') {
            let camera = CameraId::new(id).map_err(|_| StatusCode::BAD_REQUEST)?;
            view.authorize(&camera)?;
        }
    }
    Ok(Json(json!([])))
}

async fn recordings(
    Extension(view): View,
    Path(camera): Path<CameraId>,
    _: Query<NoParams>,
) -> Result<Json<Value>, StatusCode> {
    view.recordings(camera).await.map(Json)
}

pub(crate) async fn privacy(
    Extension(view): View,
    Extension(profile): Extension<crate::auth::Profile>,
    Path(camera): Path<CameraId>,
    _: Query<NoParams>,
    method: axum::http::Method,
    headers: HeaderMap,
) -> Result<StatusCode, StatusCode> {
    if !crate::ws::same_origin(&headers) {
        return Err(StatusCode::FORBIDDEN);
    }
    view.set_hold(camera, profile.username, method == axum::http::Method::PUT)
        .await
}
