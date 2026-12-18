//! The one analysis writer for a camera commits before best-effort fan-out.
//! A queued notification holds a cancellation token, never an active lease.
use crate::{Lease, MqttCamera};
use corvette_domain::{CameraId, DomainEvent};
use corvette_storage::{StorageDb, StorageError};
use futures_util::{
    StreamExt,
    stream::{self, BoxStream, SelectAll},
};
use std::sync::Arc;
use tokio::sync::broadcast::{self, error::RecvError};
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
pub(crate) struct Delivery {
    pub event: Arc<DomainEvent>,
    pub revoked: CancellationToken,
}

pub(crate) type Streams = SelectAll<BoxStream<'static, Result<Delivery, RecvError>>>;

pub(crate) struct Objects {
    pub(crate) camera: CameraId,
    sender: broadcast::Sender<Delivery>,
}
impl Objects {
    pub fn new(camera: &CameraId) -> Self {
        Self {
            camera: camera.clone(),
            sender: broadcast::channel(32).0,
        }
    }
    pub fn subscribe(&self) -> BoxStream<'static, Result<Delivery, RecvError>> {
        stream::unfold(self.sender.subscribe(), |mut rx| async move {
            Some((rx.recv().await, rx))
        })
        .boxed()
    }
}

impl Lease {
    /// Call in sample order on the camera's blocking analysis worker. An
    /// admitted transaction may finish during a hold; do not replay it.
    pub fn commit_objects(
        &self,
        db: &StorageDb,
        batch: &[DomainEvent],
        mqtt: Option<&MqttCamera>,
    ) -> Result<(), StorageError> {
        if self.revoked.is_cancelled()
            || batch.iter().any(|e| {
                e.camera != self.objects.camera || !corvette_tracking::valid_class_name(&e.label)
            })
        {
            return Err(StorageError::InvalidConfig(
                "inadmissible object batch".into(),
            ));
        }
        db.append_timeline(batch)?;
        for event in batch {
            let item = Delivery {
                event: Arc::new(event.clone()),
                revoked: self.revoked.clone(),
            };
            if let Some(target) = mqtt {
                target.publish(&item);
            }
            let _ = self.objects.sender.send(item);
        }
        Ok(())
    }
}
