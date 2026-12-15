//! Only the session owner can replace this process-local group. Validate before publishing.
use crate::{Catalog, auth::Profile};
use axum::{Extension, Json, http::StatusCode};
use corvette_domain::CameraId;
use std::{collections::BTreeSet, sync::Arc};
use tokio::sync::Mutex;

#[derive(Default, Clone)]
pub(crate) struct Favorites(Arc<Mutex<BTreeSet<CameraId>>>);

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Update {
    username: String,
    cameras: BTreeSet<CameraId>,
}

pub(crate) async fn read(Extension(group): Extension<Favorites>) -> Json<BTreeSet<CameraId>> {
    Json(group.0.lock().await.clone())
}

pub(crate) async fn replace(
    Extension(profile): Extension<Profile>,
    Extension(view): Extension<Arc<Catalog>>,
    Extension(group): Extension<Favorites>,
    Json(update): Json<Update>,
) -> Result<StatusCode, StatusCode> {
    if update.username != profile.username {
        return Err(StatusCode::FORBIDDEN);
    }
    for camera in &update.cameras {
        view.authorize(camera)?;
    }
    *group.0.lock().await = update.cameras;
    Ok(StatusCode::NO_CONTENT)
}
