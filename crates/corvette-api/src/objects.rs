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

/// One admitted analysis session's persistence writer.
/// The lease is captured at admission, never reacquired by a delayed worker.
#[derive(Clone)]
pub struct ObjectWriter {
    lease: Lease,
    db: Arc<StorageDb>,
    mqtt: Option<MqttCamera>,
}

impl ObjectWriter {
    pub fn new(lease: Lease, db: Arc<StorageDb>, mqtt: Option<MqttCamera>) -> Self {
        Self { lease, db, mqtt }
    }

    pub fn commit(&self, batch: &[DomainEvent]) -> Result<(), StorageError> {
        self.lease
            .commit_objects(&self.db, batch, self.mqtt.as_ref())
    }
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

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used)]
    use super::*;
    use crate::Privacy;
    use corvette_domain::Transition;
    use futures_util::StreamExt;
    use tokio::time::{Duration, timeout};

    // @REQ-TRK-004 @REQ-ING-006
    #[tokio::test]
    async fn revoked_writer_never_writes_or_delivers_after_resume() {
        let root = tempfile::tempdir().expect("root");
        let id = CameraId::new("door").expect("camera");
        let event = DomainEvent {
            camera: id.clone(),
            id: CameraId::new("car_1").expect("object"),
            label: "car".into(),
            score: 0.75,
            time_us: 1,
            transition: Transition::Visible,
        };
        let db = Arc::new(StorageDb::open_in_memory().expect("db"));
        let old_gate = Privacy::load(root.path(), &id, true, false).expect("old policy");
        let old_lease = old_gate.admitted().await;
        let old_writer = ObjectWriter::new(old_lease.clone(), db.clone(), None);
        let mut old_events = old_gate.objects.subscribe();
        old_lease.revoked.cancel();
        assert!(old_writer.commit(std::slice::from_ref(&event)).is_err());
        assert!(db.timeline(&id, &event.id).expect("timeline").is_empty());
        assert!(
            timeout(Duration::from_millis(20), old_events.next())
                .await
                .is_err()
        );

        let new_gate = Privacy::load(root.path(), &id, true, false).expect("new policy");
        let new_lease = new_gate.admitted().await;
        let new_writer = ObjectWriter::new(new_lease, db.clone(), None);
        let mut new_events = new_gate.objects.subscribe();
        new_writer
            .commit(std::slice::from_ref(&event))
            .expect("commit");
        let delivery = timeout(Duration::from_secs(1), new_events.next())
            .await
            .expect("fresh event")
            .expect("stream")
            .expect("delivery");
        assert_eq!(delivery.event.transition, Transition::Visible);
        assert_eq!(db.timeline(&id, &event.id).expect("timeline").len(), 1);
    }
}
