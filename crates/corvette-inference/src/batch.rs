use corvette_domain::{CameraId, HardwareTier};
use futures_util::{
    StreamExt,
    stream::{self, BoxStream, SelectAll},
};
use std::collections::BTreeMap;
use tokio::{
    sync::mpsc,
    time::{Duration, Instant, timeout_at},
};

pub struct BatchPolicy {
    pub max_batch_size: usize,
    pub max_wait_ms: u64,
}
/// One bounded inlet per camera. Producers never wait behind inference.
#[derive(Clone)]
pub struct Input<T>(mpsc::Sender<(Instant, T)>);
impl<T> Input<T> {
    pub fn try_send(&self, job: T) -> Result<(), T> {
        self.0
            .try_send((Instant::now(), job))
            .map_err(|e| e.into_inner().1)
    }
}
type Inputs<T> = BTreeMap<CameraId, Input<T>>;
type Jobs<T> = BoxStream<'static, (Instant, CameraId, T)>;
pub struct Batches<T> {
    ready: SelectAll<Jobs<T>>,
    limit: usize,
    wait: Duration,
}
impl BatchPolicy {
    /// Create once for a shared model. T carries a crop and its source frame
    /// handle (including generation); camera identity comes from the inlet.
    pub fn queues<T: Send + 'static>(
        &self,
        tier: HardwareTier,
        cameras: impl IntoIterator<Item = CameraId>,
    ) -> Option<(Inputs<T>, Batches<T>)> {
        if !matches!((self.max_batch_size, self.max_wait_ms), (1..=64, 0..=1000)) {
            return None;
        }
        let limit = if tier == HardwareTier::HighThroughput {
            self.max_batch_size
        } else {
            1
        };
        let mut inputs = BTreeMap::new();
        let mut ready = SelectAll::new();
        for id in cameras {
            let (tx, rx) = mpsc::channel(limit);
            inputs.insert(id.clone(), Input(tx));
            let stream =
                stream::unfold(
                    rx,
                    |mut rx| async move { rx.recv().await.map(|job| (job, rx)) },
                );
            ready.push(stream.map(move |(at, job)| (at, id.clone(), job)).boxed());
        }
        Some((
            inputs,
            Batches {
                ready,
                limit,
                wait: Duration::from_millis(self.max_wait_ms),
            },
        ))
    }
}
impl<T> Batches<T> {
    /// Empty only after all sources close. Count queue residence against the
    /// first job's budget; never restart the timer when another camera arrives.
    pub async fn next_batch(&mut self) -> Vec<(CameraId, T)> {
        let Some((at, id, job)) = self.ready.next().await else {
            return Vec::new();
        };
        let deadline = at + self.wait;
        let mut batch = vec![(id, job)];
        while batch.len() < self.limit && Instant::now() < deadline {
            let Ok(Some((_, id, job))) = timeout_at(deadline, self.ready.next()).await else {
                break;
            };
            batch.push((id, job));
        }
        batch
    }
}
