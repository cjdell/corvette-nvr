//! Server-timed custom events. The caller cannot supply a camera via JSON,
//! choose retention, or look up the owner of an opaque event ID.
use super::Catalog;
use crate::rest::NoParams;
use axum::{
    Extension, Json,
    extract::{Path, Query},
    http::StatusCode,
};
use corvette_domain::CameraId;
use corvette_storage::{
    StorageDb, StorageError,
    events::{Event, EventWindow},
};
use serde_json::{Value, json};
use std::{sync::Arc, time::SystemTime};

const BUSY: StatusCode = StatusCode::SERVICE_UNAVAILABLE;

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Create {
    duration: Option<u32>,
    #[serde(default)]
    pre_capture: u32,
}

impl Catalog {
    pub(crate) fn grants(&self) -> Vec<String> {
        self.cameras.keys().cloned().collect()
    }

    pub(crate) async fn events(
        &self,
        cameras: Vec<String>,
        limit: u16,
    ) -> Result<Vec<Event>, StatusCode> {
        if self.recordings.is_none() {
            return Ok(Vec::new());
        }
        self.event_io(move |db, now| db.events(&cameras, limit, now))
            .await
    }

    async fn event_io<T: Send + 'static>(
        &self,
        op: impl FnOnce(&StorageDb, i64) -> Result<T, StorageError> + Send + 'static,
    ) -> Result<T, StatusCode> {
        let db = self.recordings.clone().ok_or(StatusCode::CONFLICT)?;
        tokio::task::spawn_blocking(move || {
            let now = SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .map_err(|_| BUSY)?
                .as_secs();
            op(&db, now as i64).map_err(|_| BUSY)
        })
        .await
        .map_err(|_| BUSY)?
    }
}

pub(crate) async fn create(
    Extension(view): Extension<Arc<Catalog>>,
    Path((camera, label)): Path<(CameraId, String)>,
    _: Query<NoParams>,
    Json(options): Json<Create>,
) -> Result<Json<Value>, StatusCode> {
    let days = view
        .camera(&camera)?
        .event_days
        .ok_or(StatusCode::CONFLICT)?;
    if !corvette_tracking::valid_class_name(&label) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let window = EventWindow::bounded(options.duration, options.pre_capture, days)
        .ok_or(StatusCode::BAD_REQUEST)?;
    let id = view
        .event_io(move |db, now| db.create_event(&camera, &label, window, now))
        .await?
        .ok_or(StatusCode::TOO_MANY_REQUESTS)?;
    Ok(Json(json!({"success":true,"event_id":id})))
}

pub(crate) async fn end(
    Extension(view): Extension<Arc<Catalog>>,
    Path(id): Path<String>,
    _: Query<NoParams>,
) -> Result<StatusCode, StatusCode> {
    let grants = view.grants();
    if view
        .event_io(move |db, now| db.end_event(&id, &grants, now))
        .await?
    {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(StatusCode::NOT_FOUND)
    }
}
