//! SSDP: how UPnP devices find each other. Used both ways round: to find
//! DLNA renderers to play on, and to announce our own media server.

use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
use std::time::Duration;

use socket2::{Domain, Protocol, Socket, Type};
use tokio::net::UdpSocket;
use tokio::task::JoinHandle;

const GROUP: Ipv4Addr = Ipv4Addr::new(239, 255, 255, 250);
const PORT: u16 = 1900;
/// How long devices may cache an announcement before it must be repeated.
const MAX_AGE: u64 = 1800;
const REANNOUNCE: Duration = Duration::from_secs(300);
const SERVER: &str = "macOS/15 UPnP/1.0 NeoTorrent/1";

fn group() -> SocketAddr {
    SocketAddr::V4(SocketAddrV4::new(GROUP, PORT))
}

fn lan_v4(lan: IpAddr) -> Ipv4Addr {
    match lan {
        IpAddr::V4(ip) => ip,
        IpAddr::V6(_) => Ipv4Addr::UNSPECIFIED,
    }
}

fn header<'a>(message: &'a str, name: &str) -> Option<&'a str> {
    message.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.trim().eq_ignore_ascii_case(name).then(|| value.trim())
    })
}

/// Ask the network for devices offering `target` and collect the description
/// URLs of those that answer within `wait`.
pub async fn search(lan: IpAddr, target: &str, wait: Duration) -> Vec<String> {
    // Binding to the LAN address makes the multicast leave on that interface.
    let socket = match UdpSocket::bind((lan, 0)).await {
        Ok(socket) => socket,
        Err(_) => match UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await {
            Ok(socket) => socket,
            Err(_) => return Vec::new(),
        },
    };
    let query = format!(
        "M-SEARCH * HTTP/1.1\r\nHOST: {GROUP}:{PORT}\r\nMAN: \"ssdp:discover\"\r\nMX: 1\r\nST: {target}\r\n\r\n"
    );
    let mut seen = HashSet::new();
    let mut found = Vec::new();
    let deadline = tokio::time::Instant::now() + wait;
    let mut buf = [0u8; 2048];
    // UDP gets lost; ask twice.
    for _ in 0..2 {
        let _ = socket.send_to(query.as_bytes(), group()).await;
        let round = (tokio::time::Instant::now() + wait / 2).min(deadline);
        while let Ok(Ok((n, _))) = tokio::time::timeout_at(round, socket.recv_from(&mut buf)).await
        {
            let reply = String::from_utf8_lossy(&buf[..n]);
            if let Some(location) = header(&reply, "location") {
                if seen.insert(location.to_string()) {
                    found.push(location.to_string());
                }
            }
        }
    }
    found
}

/// What a media server announces itself as.
fn notification_types(uuid: &str) -> [String; 5] {
    [
        "upnp:rootdevice".into(),
        format!("uuid:{uuid}"),
        "urn:schemas-upnp-org:device:MediaServer:1".into(),
        "urn:schemas-upnp-org:service:ContentDirectory:1".into(),
        "urn:schemas-upnp-org:service:ConnectionManager:1".into(),
    ]
}

fn usn(uuid: &str, nt: &str) -> String {
    if nt.starts_with("uuid:") {
        nt.to_string()
    } else {
        format!("uuid:{uuid}::{nt}")
    }
}

fn notify(uuid: &str, nt: &str, location: Option<&str>) -> String {
    let usn = usn(uuid, nt);
    match location {
        Some(location) => format!(
            "NOTIFY * HTTP/1.1\r\nHOST: {GROUP}:{PORT}\r\nCACHE-CONTROL: max-age={MAX_AGE}\r\n\
             LOCATION: {location}\r\nNT: {nt}\r\nNTS: ssdp:alive\r\nSERVER: {SERVER}\r\nUSN: {usn}\r\n\r\n"
        ),
        None => format!(
            "NOTIFY * HTTP/1.1\r\nHOST: {GROUP}:{PORT}\r\nNT: {nt}\r\nNTS: ssdp:byebye\r\nUSN: {usn}\r\n\r\n"
        ),
    }
}

/// The search targets in `types` that an M-SEARCH for `st` is asking about.
fn matching<'a>(types: &'a [String], st: &str) -> Vec<&'a str> {
    types
        .iter()
        .map(String::as_str)
        .filter(|nt| st == "ssdp:all" || st == *nt)
        .collect()
}

fn listener(lan: Ipv4Addr) -> std::io::Result<UdpSocket> {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    // Port 1900 is shared with every other UPnP program on the machine.
    socket.set_reuse_address(true)?;
    socket.set_reuse_port(true)?;
    socket.set_nonblocking(true)?;
    socket.bind(&SocketAddr::from((Ipv4Addr::UNSPECIFIED, PORT)).into())?;
    socket.join_multicast_v4(&GROUP, &lan)?;
    socket.set_multicast_if_v4(&lan)?;
    UdpSocket::from_std(socket.into())
}

/// Announce a media server whose description is served at `location()`, and
/// answer searches for it, until the returned task is aborted.
pub fn announce(
    uuid: String,
    lan: impl Fn() -> IpAddr + Send + 'static,
    location: impl Fn(IpAddr) -> String + Send + 'static,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let types = notification_types(&uuid);
        let socket = match listener(lan_v4(lan())) {
            Ok(socket) => socket,
            Err(e) => {
                tracing::warn!("can't announce the media server: {e}");
                return;
            }
        };
        let mut timer = tokio::time::interval(REANNOUNCE);
        let mut buf = [0u8; 2048];
        loop {
            tokio::select! {
                _ = timer.tick() => {
                    let location = location(lan());
                    for nt in &types {
                        let message = notify(&uuid, nt, Some(&location));
                        let _ = socket.send_to(message.as_bytes(), group()).await;
                    }
                }
                received = socket.recv_from(&mut buf) => {
                    let Ok((n, from)) = received else { continue };
                    let message = String::from_utf8_lossy(&buf[..n]);
                    if !message.starts_with("M-SEARCH") {
                        continue;
                    }
                    let Some(st) = header(&message, "st") else { continue };
                    let location = location(lan());
                    for nt in matching(&types, st) {
                        let reply = format!(
                            "HTTP/1.1 200 OK\r\nCACHE-CONTROL: max-age={MAX_AGE}\r\nEXT:\r\n\
                             LOCATION: {location}\r\nSERVER: {SERVER}\r\nST: {nt}\r\nUSN: {}\r\n\r\n",
                            usn(&uuid, nt)
                        );
                        let _ = socket.send_to(reply.as_bytes(), from).await;
                    }
                }
            }
        }
    })
}

/// Tell the network the media server is gone.
pub async fn withdraw(uuid: &str, lan: IpAddr) {
    let Ok(socket) = UdpSocket::bind((lan, 0)).await else {
        return;
    };
    for nt in notification_types(uuid) {
        let _ = socket
            .send_to(notify(uuid, &nt, None).as_bytes(), group())
            .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headers_are_case_insensitive() {
        let reply = "HTTP/1.1 200 OK\r\nLocation: http://10.0.0.5:8080/desc.xml\r\nST: x\r\n\r\n";
        assert_eq!(
            header(reply, "LOCATION"),
            Some("http://10.0.0.5:8080/desc.xml")
        );
        assert_eq!(header(reply, "usn"), None);
    }

    #[test]
    fn searches_match_what_we_announce() {
        let types = notification_types("abc");
        assert_eq!(matching(&types, "ssdp:all").len(), 5);
        assert_eq!(matching(&types, "upnp:rootdevice"), vec!["upnp:rootdevice"]);
        assert_eq!(matching(&types, "uuid:abc"), vec!["uuid:abc"]);
        assert!(matching(&types, "urn:schemas-upnp-org:device:MediaRenderer:1").is_empty());
    }

    #[test]
    fn notifications() {
        let alive = notify("abc", "upnp:rootdevice", Some("http://h/d.xml"));
        assert!(alive.contains("NTS: ssdp:alive\r\n"));
        assert!(alive.contains("USN: uuid:abc::upnp:rootdevice\r\n"));
        assert!(alive.contains("LOCATION: http://h/d.xml\r\n"));
        let bye = notify("abc", "uuid:abc", None);
        assert!(bye.contains("NTS: ssdp:byebye\r\nUSN: uuid:abc\r\n"));
    }
}
