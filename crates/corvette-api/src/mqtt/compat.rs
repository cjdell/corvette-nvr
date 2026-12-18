//! Frigate compatibility only. Authorization of publishers belongs to the
//! isolated broker ACL: MQTT does not convey a publisher's login to subscribers.
use super::*;
use crate::objects::Delivery;
use corvette_domain::{DomainEvent, Transition};
use corvette_tracking::Detector;
use tokio::sync::{broadcast, watch};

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
    events: Option<broadcast::Sender<Delivery>>,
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

    pub(crate) fn publish(&self, item: &Delivery) -> bool {
        let Some(events) = &self.events else {
            return false;
        };
        self.camera == item.event.camera
            && !item.revoked.is_cancelled()
            && events.send(item.clone()).is_ok()
    }
}

pub(super) fn packet(event: &DomainEvent) -> Packet {
    let kind = match event.transition {
        Transition::Visible => "new",
        Transition::Gone => "end",
        _ => "update",
    };
    let body = serde_json::json!({"type":kind,"before":{},"after":event});
    Packet::Publish(Publish::new(
        "frigate/events",
        QoS::AtMostOnce,
        body.to_string(),
        None,
    ))
}

pub(super) struct Compat {
    cameras: BTreeMap<CameraId, MqttCamera>,
    commands: BTreeMap<String, Command>,
    events: broadcast::Sender<Delivery>,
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
    pub(super) fn subscribe(&self) -> broadcast::Receiver<Delivery> {
        self.events.subscribe()
    }
}
impl MqttSource {
    pub fn camera(&self, id: &CameraId) -> Option<MqttCamera> {
        self.compat.as_ref()?.cameras.get(id).cloned()
    }
}

// A fresh receiver only after admission. No backlog for the next connection.
pub(super) async fn outgoing(receiver: &mut Option<broadcast::Receiver<Delivery>>) -> Delivery {
    let Some(rx) = receiver else {
        return std::future::pending().await;
    };
    loop {
        // The source owns the sender for the duration of the session. Lag
        // discards old events rather than blocking analysis or recording.
        if let Ok(event) = rx.recv().await
            && !event.revoked.is_cancelled()
        {
            return event;
        }
    }
}
