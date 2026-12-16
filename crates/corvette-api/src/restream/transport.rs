//! Only unicast to the control peer. No client-selected destination or multicast.
use std::{
    io::{self, ErrorKind::InvalidInput, IoSlice},
    net::{IpAddr, Ipv4Addr},
};
use tokio::{
    io::{AsyncWriteExt, Interest},
    net::{UdpSocket, tcp::OwnedWriteHalf},
};

pub(super) enum Transport {
    Interleaved(u8),
    Udp { rtp: UdpSocket, _rtcp: UdpSocket },
}

fn pair(s: &str) -> Option<(u16, u16)> {
    let (a, b) = s.split_once('-')?;
    let a: u16 = a.parse().ok()?;
    let b = b.parse().ok()?;
    (a.checked_add(1)? == b).then_some((a, b))
}

impl Transport {
    pub async fn setup(offer: &str, peer: IpAddr) -> io::Result<(Self, String)> {
        let mut fields = offer.split(';').map(str::trim);
        let proto = fields.next().ok_or(InvalidInput)?;
        if fields.next() != Some("unicast") {
            return Err(InvalidInput.into());
        }
        let (key, range) = fields
            .next()
            .and_then(|s| s.split_once('='))
            .ok_or(InvalidInput)?;
        let (a, b) = pair(range).ok_or(InvalidInput)?;
        if fields.any(|p| !p.eq_ignore_ascii_case("mode=play")) {
            return Err(InvalidInput.into());
        }
        match (proto, key) {
            ("RTP/AVP/TCP", "interleaved") if u8::try_from(b).is_ok() => Ok((
                Self::Interleaved(a as u8),
                format!("RTP/AVP/TCP;unicast;interleaved={a}-{b}"),
            )),
            ("RTP/AVP" | "RTP/AVP/UDP", "client_port") if a >= 1024 => {
                let (rtp, rtcp) = udp_pair().await?;
                rtp.connect((peer, a)).await?;
                let first = rtp.local_addr()?.port();
                let second = rtcp.local_addr()?.port();
                Ok((
                    Self::Udp { rtp, _rtcp: rtcp },
                    format!("RTP/AVP;unicast;client_port={a}-{b};server_port={first}-{second}"),
                ))
            }
            _ => Err(InvalidInput.into()),
        }
    }
    pub fn interleave(&self, header: &mut Vec<u8>, size: usize) {
        if let Self::Interleaved(channel) = self {
            header.extend([b'$', *channel]);
            header.extend((size as u16).to_be_bytes());
        }
    }
    pub async fn write(
        &self,
        out: &mut OwnedWriteHalf,
        header: &[u8],
        payload: &[u8],
    ) -> io::Result<()> {
        let mut slices = [IoSlice::new(header), IoSlice::new(payload)];
        match self {
            Self::Interleaved(_) => {
                let mut remaining = &mut slices[..];
                while !remaining.is_empty() {
                    let n = out.write_vectored(remaining).await?;
                    if n == 0 {
                        return Err(io::ErrorKind::WriteZero.into());
                    }
                    IoSlice::advance_slices(&mut remaining, n);
                }
            }
            Self::Udp { rtp, .. } => {
                rtp.async_io(Interest::WRITABLE, || {
                    socket2::SockRef::from(rtp).send_vectored(&slices)
                })
                .await?;
            }
        }
        Ok(())
    }
}

async fn udp_pair() -> io::Result<(UdpSocket, UdpSocket)> {
    for _ in 0..16 {
        let rtp = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let port = rtp.local_addr()?.port();
        if let Some(next) = port.checked_add(1)
            && let Ok(rtcp) = UdpSocket::bind((Ipv4Addr::LOCALHOST, next)).await
        {
            return Ok((rtp, rtcp));
        }
    }
    Err(io::ErrorKind::AddrNotAvailable.into())
}

// @REQ-STR-005
#[tokio::test]
async fn reject_redirects_multicast_privileged_and_malformed_ranges() {
    for offer in [
        "RTP/AVP;multicast;client_port=5000-5001",
        "RTP/AVP;unicast;client_port=4000-4001;destination=192.0.2.1",
        "RTP/AVP;unicast;client_port=1023-1024",
        "RTP/AVP/TCP;unicast;interleaved=255-256",
        "RTP/AVP/TCP;unicast;interleaved=0-2",
    ] {
        assert!(
            Transport::setup(offer, Ipv4Addr::LOCALHOST.into())
                .await
                .is_err(),
            "{offer}"
        );
    }
}
