//! Explicitly mounted loopback RTSP service. A mount never knows an upstream URL.
mod control;
mod rtp;
mod transport;
use crate::sessions::{DigestId, digest};
use base64::{Engine, engine::general_purpose::STANDARD};
use corvette_domain::CameraId;
use corvette_media::PacketBus;
use corvette_security::SecretValue;
use std::{collections::BTreeMap, io, net::Ipv4Addr, sync::Arc, time::Duration};
use tokio::{net::TcpListener, sync::watch, task::JoinSet, time};
use zeroize::Zeroizing;

#[derive(Clone)]
pub struct Publisher(watch::Sender<Option<Arc<PacketBus>>>);
impl Publisher {
    /// Replace on every upstream epoch. A disconnected camera invalidates active sessions.
    pub fn set_source(&self, bus: Option<Arc<PacketBus>>) {
        self.0.send_replace(bus);
    }
}
struct Mount {
    privacy: Arc<crate::Privacy>,
    credential: DigestId,
    source: watch::Receiver<Option<Arc<PacketBus>>>,
}
#[derive(Default)]
pub struct Mounts(BTreeMap<String, Mount>);
impl Mounts {
    pub fn register(
        &mut self,
        id: &CameraId,
        secret: &SecretValue,
        privacy: Arc<crate::Privacy>,
    ) -> Publisher {
        let plain = Zeroizing::new(format!("{id}:{}", secret.expose_secret()));
        let encoded = Zeroizing::new(STANDARD.encode(plain.as_bytes()));
        let (tx, source) = watch::channel(None);
        self.0.insert(
            id.to_string(),
            Mount {
                privacy,
                credential: digest(&encoded),
                source,
            },
        );
        Publisher(tx)
    }
}

pub struct Listener {
    socket: TcpListener,
    mounts: Arc<Mounts>,
}
impl Listener {
    pub async fn bind(port: u16, mounts: Arc<Mounts>) -> io::Result<Self> {
        Ok(Self {
            socket: TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await?,
            mounts,
        })
    }
    pub async fn serve(self) -> ! {
        let mut clients = JoinSet::new();
        loop {
            tokio::select! {
                _ = clients.join_next(), if !clients.is_empty() => {},
                next = self.socket.accept(), if clients.len() < 16 => match next {
                    Ok((socket, peer)) => {
                        clients.spawn(control::client(socket, peer.ip(), self.mounts.clone()));
                    }
                    Err(_) => time::sleep(Duration::from_millis(100)).await,
                }
            }
        }
    }
}
