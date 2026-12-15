//! SSDP (UPnP Device Architecture 1.0 §1): the multicast discovery that lets a
//! TV list the media server. Answers `M-SEARCH` requests for the root device,
//! its UUID, the MediaServer device type and its two services; announces them
//! with `NOTIFY ssdp:alive` at start, a second later and every 15 minutes
//! (they are valid for 30), and sends `ssdp:byebye` when stopped. It follows
//! the LAN address: without one, or without the port, it retries with
//! backoff, and when the address changes it withdraws the old one and
//! announces the new.
//!
//! Only requests from LAN and link-local addresses ([`super::lan_peer`]) are
//! answered, and at most [`REPLIES_PER_SECOND`] datagrams a second go out,
//! so the responder can be neither a reflector to the internet nor an
//! amplifier. Replies are sent at once rather than spread over `MX` seconds:
//! one server answering a handful of TVs does not flood anything.

use std::{
    io,
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

const PORT: u16 = 1900;
const GROUP: Ipv4Addr = Ipv4Addr::new(239, 255, 255, 250);
/// How long an announcement is valid (`CACHE-CONTROL: max-age`).
const MAX_AGE: u32 = 1800;
/// How often it is repeated: half of [`MAX_AGE`].
const REANNOUNCE: Duration = Duration::from_secs(900);
/// UDA 1.0 §1.1.2: a TTL of 4 by default; 2 keeps it to the LAN in practice.
const MULTICAST_TTL: u32 = 2;
/// Most datagrams sent in answer to searches in one second.
const REPLIES_PER_SECOND: u32 = 64;

/// What the responder advertises.
#[derive(Clone, Debug)]
pub(crate) struct Advert {
    pub(crate) uuid: String,
    /// The device description's URL.
    pub(crate) location: String,
}

impl Advert {
    /// The notification types (search targets) this server answers, root first.
    fn targets(&self) -> [String; 5] {
        [
            "upnp:rootdevice".to_owned(),
            format!("uuid:{}", self.uuid),
            super::xml::DEVICE.to_owned(),
            super::xml::CDS.to_owned(),
            super::xml::CMS.to_owned(),
        ]
    }

    fn usn(&self, target: &str) -> String {
        if target.starts_with("uuid:") {
            target.to_owned()
        } else {
            format!("uuid:{}::{target}", self.uuid)
        }
    }

    /// The targets a search for `st` gets one reply each for.
    pub(crate) fn matching(&self, st: &str) -> Vec<String> {
        let targets = self.targets();
        if st == "ssdp:all" {
            return targets.into();
        }
        targets
            .into_iter()
            .filter(|target| target.eq_ignore_ascii_case(st))
            .collect()
    }

    /// The unicast reply to a search, for `target`.
    pub(crate) fn reply(&self, target: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\nCACHE-CONTROL: max-age={MAX_AGE}\r\nEXT:\r\nLOCATION: {}\r\nSERVER: {}\r\nST: {target}\r\nUSN: {}\r\nContent-Length: 0\r\n\r\n",
            self.location,
            server(),
            self.usn(target),
        )
    }

    /// A multicast `NOTIFY` for `target`: `alive`, or else `byebye`.
    pub(crate) fn notify(&self, target: &str, alive: bool) -> String {
        if alive {
            format!(
                "NOTIFY * HTTP/1.1\r\nHOST: {GROUP}:{PORT}\r\nCACHE-CONTROL: max-age={MAX_AGE}\r\nLOCATION: {}\r\nNT: {target}\r\nNTS: ssdp:alive\r\nSERVER: {}\r\nUSN: {}\r\n\r\n",
                self.location,
                server(),
                self.usn(target),
            )
        } else {
            format!(
                "NOTIFY * HTTP/1.1\r\nHOST: {GROUP}:{PORT}\r\nNT: {target}\r\nNTS: ssdp:byebye\r\nUSN: {}\r\n\r\n",
                self.usn(target),
            )
        }
    }
}

/// `OS/version UPnP/1.0 product/version`, as UDA asks.
fn server() -> String {
    format!(
        "{}/1.0 UPnP/1.0 seedpipe/{}",
        std::env::consts::OS,
        env!("CARGO_PKG_VERSION")
    )
}

/// The search target of an `M-SEARCH * HTTP/1.1` with `MAN: "ssdp:discover"`,
/// or `None` for anything else (notifications, replies, other methods).
pub(crate) fn search_target(message: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(message).ok()?;
    let mut lines = text.lines();
    let request = lines.next()?.trim();
    let mut words = request.split_ascii_whitespace();
    if words.next() != Some("M-SEARCH")
        || words.next() != Some("*")
        || !words.next()?.starts_with("HTTP/1.")
    {
        return None;
    }
    let (mut man, mut st) = (false, None);
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        if name.trim().eq_ignore_ascii_case("MAN") {
            man = value.trim_matches('"') == "ssdp:discover";
        } else if name.trim().eq_ignore_ascii_case("ST") {
            st = Some(value.to_owned());
        }
    }
    st.filter(|st| man && !st.is_empty())
}

/// Replies sent this second, to keep to [`REPLIES_PER_SECOND`].
struct Budget {
    since: Instant,
    sent: u32,
}

impl Budget {
    fn take(&mut self, now: Instant) -> bool {
        if now.duration_since(self.since) >= Duration::from_secs(1) {
            self.since = now;
            self.sent = 0;
        }
        self.sent += 1;
        self.sent <= REPLIES_PER_SECOND
    }
}

/// The running responder; dropping it sends `ssdp:byebye` and stops it.
pub struct Ssdp {
    task: tokio::task::JoinHandle<()>,
    state: Arc<Mutex<State>>,
}

/// Shared by the responder and [`Ssdp`]'s drop: what is advertised, and
/// whether it was stopped. Advertising and withdrawing happen under its lock,
/// so a task that is still running when it is dropped cannot announce again.
struct State {
    live: Option<Live>,
    stopped: bool,
    server: Arc<super::DlnaServer>,
}

impl State {
    /// Withdraw what is advertised (`ssdp:byebye`), if anything.
    fn withdraw(&mut self) {
        if let Some(live) = self.live.take() {
            live.byebye();
        }
        self.server.advertise(None);
    }
}

/// What is advertised now, and a socket to withdraw it from.
struct Live {
    goodbye: std::net::UdpSocket,
    advert: Advert,
}

impl Live {
    fn byebye(&self) {
        self.send(false);
    }

    /// `ssdp:alive` (or byebye) for every target.
    fn send(&self, alive: bool) {
        let group = SocketAddrV4::new(GROUP, PORT);
        for target in self.advert.targets() {
            let _ = self
                .goodbye
                .send_to(self.advert.notify(&target, alive).as_bytes(), group);
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Ssdp {
    /// The device description URL advertised now; `None` while there is no
    /// LAN address or UDP port 1900 is refused (it keeps retrying).
    pub fn location(&self) -> Option<String> {
        lock(&self.state)
            .live
            .as_ref()
            .map(|live| live.advert.location.clone())
    }
}

impl Drop for Ssdp {
    fn drop(&mut self) {
        self.task.abort();
        let mut state = lock(&self.state);
        state.stopped = true;
        state.withdraw();
    }
}

/// First wait before trying again when there is no address or the port is
/// refused; it doubles up to [`RETRY_MAX`].
const RETRY_MIN: Duration = Duration::from_secs(2);
const RETRY_MAX: Duration = Duration::from_secs(60);
/// How often the LAN address is looked up again (Wi-Fi reconnects, DHCP).
const RECHECK: Duration = Duration::from_secs(30);
const SOCKET_FAILED: &str = "SSDP socket failed";
/// A socket that served this long before failing starts the backoff afresh.
const HEALTHY: Duration = Duration::from_secs(60);

/// Advertise `server`'s description at `http://{address()}:port/dlna/device.xml`
/// and answer searches. `address` is the IPv4 LAN address of the moment:
/// while it is `None`, or UDP port 1900 cannot be had, it retries with
/// backoff; it is looked up again every 30 seconds, and when it changes the
/// old address is withdrawn (`ssdp:byebye`) and the new one announced. Keeps
/// [`super::DlnaServer::advertise`] current. Call it in a Tokio runtime.
pub fn start_ssdp(
    server: Arc<super::DlnaServer>,
    port: u16,
    address: impl Fn() -> Option<Ipv4Addr> + Send + Sync + 'static,
) -> Ssdp {
    let state = Arc::new(Mutex::new(State {
        live: None,
        stopped: false,
        server: server.clone(),
    }));
    let task = tokio::spawn(supervise(server, port, address, state.clone()));
    Ssdp { task, state }
}

async fn supervise(
    server: Arc<super::DlnaServer>,
    port: u16,
    address: impl Fn() -> Option<Ipv4Addr> + Send + Sync,
    state: Arc<Mutex<State>>,
) {
    let mut retry = RETRY_MIN;
    // The last problem logged, so a retry loop does not repeat it.
    let mut reported = String::new();
    loop {
        let bound = match address() {
            None => Err("no IPv4 LAN address yet".to_owned()),
            Some(ip) => bind(ip)
                .and_then(|socket| Ok((ip, socket.try_clone()?, socket)))
                .map_err(|error| format!("cannot use UDP port 1900 on {ip}: {error}")),
        };
        let (ip, goodbye, socket) = match bound {
            Ok(bound) => bound,
            Err(problem) => {
                report(&mut reported, problem);
                tokio::time::sleep(retry).await;
                retry = (retry * 2).min(RETRY_MAX);
                continue;
            }
        };
        let Ok(socket) = tokio::net::UdpSocket::from_std(socket) else {
            tokio::time::sleep(retry).await;
            continue;
        };
        let advert = Advert {
            uuid: server.uuid.clone(),
            location: format!("http://{ip}:{port}/dlna/device.xml"),
        };
        {
            // Publish and announce together, unless stopped meanwhile.
            let mut state = lock(&state);
            if state.stopped {
                return;
            }
            let live = Live {
                goodbye,
                advert: advert.clone(),
            };
            live.send(true);
            state.live = Some(live);
            server.advertise(Some(SocketAddrV4::new(ip, port)));
        }
        // A socket that keeps failing keeps its backoff and stays quiet;
        // anything else that kept it from binding is over.
        if !reported.starts_with(SOCKET_FAILED) {
            tracing::info!(location = %advert.location, "DLNA: advertising");
            reported.clear();
            retry = RETRY_MIN;
        }
        let up = Instant::now();
        let ended = answer(socket, &advert, || address() == Some(ip)).await;
        // Withdraw the old address before announcing anything new.
        lock(&state).withdraw();
        match ended {
            Ended::Moved => {
                retry = RETRY_MIN;
                reported.clear();
            }
            Ended::Failed(error) => {
                if up.elapsed() >= HEALTHY {
                    retry = RETRY_MIN;
                    reported.clear();
                }
                report(&mut reported, format!("{SOCKET_FAILED}: {error}"));
                tokio::time::sleep(retry).await;
                retry = (retry * 2).min(RETRY_MAX);
            }
        }
    }
}

/// Log `problem` unless it is the one logged last.
fn report(reported: &mut String, problem: String) {
    if problem != *reported {
        tracing::warn!("DLNA: {problem}; retrying");
        *reported = problem;
    }
}

/// A multicast socket on UDP 1900 joined on the interface with address `ip`.
fn bind(ip: Ipv4Addr) -> io::Result<std::net::UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    // Share the port with the system's own SSDP service and other servers.
    socket.set_reuse_address(true)?;
    #[cfg(all(unix, not(any(target_os = "solaris", target_os = "illumos"))))]
    socket.set_reuse_port(true)?;
    socket.bind(&SocketAddr::from((Ipv4Addr::UNSPECIFIED, PORT)).into())?;
    socket.join_multicast_v4(&GROUP, &ip)?;
    socket.set_multicast_if_v4(&ip)?;
    socket.set_multicast_ttl_v4(MULTICAST_TTL)?;
    socket.set_nonblocking(true)?;
    Ok(socket.into())
}

/// Why [`answer`] stopped.
enum Ended {
    /// The LAN address changed.
    Moved,
    Failed(io::Error),
}

/// Announce and answer searches until `still` (checked every [`RECHECK`])
/// says the address changed, or the socket fails.
async fn answer(socket: tokio::net::UdpSocket, advert: &Advert, still: impl Fn() -> bool) -> Ended {
    let group = SocketAddr::from((GROUP, PORT));
    let announce = || async {
        for target in advert.targets() {
            let _ = socket
                .send_to(advert.notify(&target, true).as_bytes(), group)
                .await;
        }
    };
    // The first round went out when it was published; a second a second
    // later (UDP may drop the first), then periodically.
    let mut again = tokio::time::interval_at(
        tokio::time::Instant::now() + Duration::from_secs(1),
        REANNOUNCE,
    );
    let mut recheck = tokio::time::interval_at(tokio::time::Instant::now() + RECHECK, RECHECK);
    let mut budget = Budget {
        since: Instant::now(),
        sent: 0,
    };
    let mut buf = vec![0u8; 2048];
    loop {
        tokio::select! {
            _ = again.tick() => announce().await,
            _ = recheck.tick() => if !still() {
                return Ended::Moved;
            },
            received = socket.recv_from(&mut buf) => {
                let (len, from) = match received {
                    Ok(received) => received,
                    // An ICMP error from an earlier reply, on some systems.
                    Err(error) if error.kind() == io::ErrorKind::ConnectionReset => continue,
                    Err(error) => return Ended::Failed(error),
                };
                if !super::lan_peer(from.ip()) {
                    continue;
                }
                let Some(st) = search_target(&buf[..len]) else { continue };
                for target in advert.matching(&st) {
                    if !budget.take(Instant::now()) {
                        break;
                    }
                    let _ = socket.send_to(advert.reply(&target).as_bytes(), from).await;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn advert() -> Advert {
        Advert {
            uuid: "4d696e69-444c-164e-9d41-b827eb000001".into(),
            location: "http://192.168.1.5:7373/dlna/device.xml".into(),
        }
    }

    /// A search as Samsung TVs send it (CRLF, quoted MAN).
    fn search(st: &str) -> String {
        format!(
            "M-SEARCH * HTTP/1.1\r\nHOST: 239.255.255.250:1900\r\nMAN: \"ssdp:discover\"\r\nMX: 2\r\nST: {st}\r\n\r\n"
        )
    }

    /// The headers of a message, names upper-cased.
    fn headers(message: &str) -> Vec<(String, String)> {
        message
            .lines()
            .skip(1)
            .filter_map(|line| line.split_once(':'))
            .map(|(name, value)| (name.to_ascii_uppercase(), value.trim().to_owned()))
            .collect()
    }

    fn header(message: &str, name: &str) -> Option<String> {
        headers(message)
            .into_iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v)
    }

    #[test]
    fn searches_are_parsed() {
        assert_eq!(
            search_target(search("ssdp:all").as_bytes()).as_deref(),
            Some("ssdp:all")
        );
        // Bare LF line ends and lower-case names, as some control points send.
        let loose = "M-SEARCH * HTTP/1.1\nman: ssdp:discover\nst: upnp:rootdevice\n\n";
        assert_eq!(
            search_target(loose.as_bytes()).as_deref(),
            Some("upnp:rootdevice")
        );
        for other in [
            "NOTIFY * HTTP/1.1\r\nNT: upnp:rootdevice\r\nNTS: ssdp:alive\r\n\r\n".to_owned(),
            "HTTP/1.1 200 OK\r\nST: ssdp:all\r\n\r\n".to_owned(),
            search("ssdp:all").replace("ssdp:discover", "ssdp:other"),
            search(""),
            "M-SEARCH".to_owned(),
        ] {
            assert_eq!(search_target(other.as_bytes()), None, "{other}");
        }
        assert_eq!(search_target(&[0xff, 0xfe]), None);
    }

    #[test]
    fn searches_match_our_targets_only() {
        let advert = advert();
        assert_eq!(advert.matching("ssdp:all").len(), 5);
        assert_eq!(
            advert.matching("urn:schemas-upnp-org:device:MediaServer:1"),
            ["urn:schemas-upnp-org:device:MediaServer:1"]
        );
        assert_eq!(
            advert
                .matching("uuid:4d696e69-444c-164e-9d41-b827eb000001")
                .len(),
            1
        );
        assert!(
            advert
                .matching("urn:schemas-upnp-org:device:MediaRenderer:1")
                .is_empty()
        );
        assert!(advert.matching("uuid:other").is_empty());
    }

    #[test]
    fn a_reply_names_the_description_and_the_target() {
        let advert = advert();
        let reply = advert.reply("urn:schemas-upnp-org:service:ContentDirectory:1");
        assert!(reply.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(reply.ends_with("\r\n\r\n"));
        assert_eq!(
            header(&reply, "CACHE-CONTROL").as_deref(),
            Some("max-age=1800")
        );
        assert_eq!(header(&reply, "EXT").as_deref(), Some(""));
        assert_eq!(
            header(&reply, "LOCATION").as_deref(),
            Some("http://192.168.1.5:7373/dlna/device.xml")
        );
        assert_eq!(
            header(&reply, "USN").as_deref(),
            Some(
                "uuid:4d696e69-444c-164e-9d41-b827eb000001::urn:schemas-upnp-org:service:ContentDirectory:1"
            )
        );
        assert!(header(&reply, "SERVER").is_some_and(|s| s.contains(" UPnP/1.0 seedpipe/")));
        // The UUID target's USN is the UUID alone.
        let uuid = advert.reply("uuid:4d696e69-444c-164e-9d41-b827eb000001");
        assert_eq!(
            header(&uuid, "USN").as_deref(),
            Some("uuid:4d696e69-444c-164e-9d41-b827eb000001")
        );
    }

    #[test]
    fn notifications_announce_and_withdraw() {
        let advert = advert();
        let alive = advert.notify("upnp:rootdevice", true);
        assert!(alive.starts_with("NOTIFY * HTTP/1.1\r\n"));
        assert_eq!(
            header(&alive, "HOST").as_deref(),
            Some("239.255.255.250:1900")
        );
        assert_eq!(header(&alive, "NTS").as_deref(), Some("ssdp:alive"));
        assert_eq!(header(&alive, "NT").as_deref(), Some("upnp:rootdevice"));
        assert!(header(&alive, "LOCATION").is_some());
        let bye = advert.notify("upnp:rootdevice", false);
        assert_eq!(header(&bye, "NTS").as_deref(), Some("ssdp:byebye"));
        assert_eq!(header(&bye, "LOCATION"), None);
        assert_eq!(
            header(&bye, "USN").as_deref(),
            Some("uuid:4d696e69-444c-164e-9d41-b827eb000001::upnp:rootdevice")
        );
        // Our own NOTIFYs looped back are not searches.
        assert_eq!(search_target(alive.as_bytes()), None);
    }

    #[test]
    fn replies_are_limited_per_second() {
        let start = Instant::now();
        let mut budget = Budget {
            since: start,
            sent: 0,
        };
        assert_eq!(
            (0..100).filter(|_| budget.take(start)).count(),
            REPLIES_PER_SECOND as usize
        );
        assert!(budget.take(start + Duration::from_secs(1)));
    }
}
