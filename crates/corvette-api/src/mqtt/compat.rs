//! Frigate compatibility only. Authorization of publishers belongs to the
//! isolated broker ACL: MQTT does not convey a publisher's login to subscribers.
use super::*;
use corvette_tracking::{Detection, Detector};
use tokio::sync::{broadcast, watch};
use tokio_util::sync::CancellationToken;

type Overrides = BTreeMap<CameraId, bool>;
struct Command {
    name: CameraId,
    state: watch::Sender<Overrides>,
}
impl Command {
    fn receive(&self, packet: &Publish) {
        if packet.retain || packet.dup {
            return;
        }
        let enabled = match packet.payload.as_ref() {
            b"ON" => true,
            b"OFF" => false,
            _ => return,
        };
        self.state
            .send_if_modified(|state| state.insert(self.name.clone(), enabled) != Some(enabled));
    }
}

/// One receiver per analysis session. Always clone from the plan's unread
/// receiver so decoder resets also apply all overrides since startup.
#[derive(Clone)]
pub struct MqttCamera {
    camera: CameraId,
    state: watch::Receiver<Overrides>,
    events: Option<broadcast::Sender<Event>>,
}
impl MqttCamera {
    pub(super) fn pending(&self) -> bool {
        self.state.has_changed().unwrap_or(false)
    }
    pub fn apply(&mut self, detector: &mut Detector) {
        if self.pending() {
            for (name, enabled) in self.state.borrow_and_update().iter() {
                detector.set_motion_mask(name.as_str(), *enabled);
            }
        }
    }

    /// Best effort only. The caller supplies the admitted generation and the
    /// resolved detection on first confirmation, not a raw model class number.
    pub fn visible(&self, lease: &crate::Lease, id: &CameraId, detection: Detection<'_>) -> bool {
        let Some(events) = &self.events else {
            return false;
        };
        if lease.revoked.is_cancelled() || !corvette_tracking::valid_class_name(detection.label) {
            return false;
        }
        let body = serde_json::json!({"type":"new", "before":{}, "after":{
            "camera":self.camera,"id":id,"label":detection.label,"score":detection.confidence
        }});
        events
            .send(Event {
                revoked: lease.revoked.clone(),
                packet: Publish::new("frigate/events", QoS::AtMostOnce, body.to_string(), None),
            })
            .is_ok()
    }
}

#[derive(Clone)]
pub(super) struct Event {
    revoked: CancellationToken,
    packet: Publish,
}

pub(super) struct Compat {
    cameras: BTreeMap<CameraId, MqttCamera>,
    commands: BTreeMap<String, Command>,
    events: broadcast::Sender<Event>,
}
impl Compat {
    pub(super) fn new(config: &corvette_config::FrigateMqtt) -> Self {
        let events = broadcast::channel(32).0;
        let mut commands = BTreeMap::new();
        let mut cameras = BTreeMap::new();
        for (camera, grant) in &config.bindings {
            let (tx, state) = watch::channel(Overrides::new());
            for name in &grant.motion_masks {
                let topic = format!("frigate/{camera}/motion_mask/{name}/set");
                commands.insert(
                    topic,
                    Command {
                        name: name.clone(),
                        state: tx.clone(),
                    },
                );
            }
            cameras.insert(
                camera.clone(),
                MqttCamera {
                    camera: camera.clone(),
                    state,
                    events: grant.events.then(|| events.clone()),
                },
            );
        }
        Self {
            cameras,
            commands,
            events,
        }
    }
    pub(super) fn topics(&self) -> impl Iterator<Item = &String> {
        self.commands.keys()
    }
    pub(super) fn dispatch(&self, topic: &str, packet: &Publish) -> Option<()> {
        self.commands.get(topic)?.receive(packet);
        Some(())
    }
    pub(super) fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.events.subscribe()
    }
}
impl MqttSource {
    pub fn camera(&self, id: &CameraId) -> Option<MqttCamera> {
        self.compat.as_ref()?.cameras.get(id).cloned()
    }
}

// A fresh receiver only after SUBACK. No backlog for the next connection.
pub(super) async fn outgoing(receiver: &mut Option<broadcast::Receiver<Event>>) -> Packet {
    let Some(rx) = receiver else {
        return std::future::pending().await;
    };
    loop {
        // The source owns the sender for the duration of the session. Lag
        // discards old events rather than blocking analysis or recording.
        if let Ok(event) = rx.recv().await
            && !event.revoked.is_cancelled()
        {
            return Packet::Publish(event.packet);
        }
    }
}
