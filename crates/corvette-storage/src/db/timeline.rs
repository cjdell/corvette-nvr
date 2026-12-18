//! Bounded journal, separate from manual recording pins. Per-camera sequence
//! numbers preserve insertion order across ties and backwards clock changes.
use crate::{StorageDb, StorageError};
use corvette_domain::{CameraId, DomainEvent};
use rusqlite::params;

pub(super) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS object_timeline (
    camera TEXT NOT NULL,
    seq INTEGER NOT NULL,
    object_id TEXT NOT NULL,
    payload TEXT NOT NULL CHECK(length(CAST(payload AS BLOB)) <= 2048),
    PRIMARY KEY(camera, seq)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS object_history ON object_timeline(camera, object_id, seq);
CREATE TRIGGER IF NOT EXISTS bound_timeline AFTER INSERT ON object_timeline
BEGIN
    DELETE FROM object_timeline WHERE camera=NEW.camera AND seq=NEW.seq-16384;
END;";

impl StorageDb {
    /// Commit one detector batch atomically before fan-out. No DB lock for
    /// quiet frames. Synchronous: never call from the ingest pump.
    pub fn append_timeline(&self, events: &[DomainEvent]) -> Result<(), StorageError> {
        if events.is_empty() {
            return Ok(());
        }
        let mut conn = self.connection();
        let tx = conn.transaction()?;
        {
            let mut insert = tx.prepare_cached(
                "INSERT INTO object_timeline(camera,seq,object_id,payload)
                 SELECT ?1,coalesce(max(seq),0)+1,?2,?3 FROM object_timeline WHERE camera=?1",
            )?;
            for event in events {
                if !(0.0..=1.).contains(&event.score) {
                    return Err(StorageError::InvalidConfig("event score".into()));
                }
                let payload = serde_json::to_string(event)
                    .map_err(|_| StorageError::InvalidConfig("event payload".into()))?;
                insert.execute(params![event.camera.as_str(), event.id.as_str(), payload])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Retained transitions only, oldest first; a busy camera can evict the
    /// beginning of a long-lived object's history.
    pub fn timeline(
        &self,
        camera: &CameraId,
        id: &CameraId,
    ) -> Result<Vec<DomainEvent>, StorageError> {
        let conn = self.connection();
        let mut query = conn.prepare_cached(
            "SELECT payload FROM object_timeline WHERE camera=?1 AND object_id=?2 ORDER BY seq",
        )?;
        let rows = query.query_map([camera.as_str(), id.as_str()], |row| {
            row.get::<_, String>(0)
        })?;
        rows.map(|row| {
            serde_json::from_str(&row?)
                .map_err(|_| StorageError::InvalidConfig("stored event".into()))
        })
        .collect()
    }
}
