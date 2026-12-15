//! UPnP IGD port mapping (UPnP Device Architecture 1.0 with the
//! WANIPConnection and WANPPPConnection services): find the gateways with an
//! SSDP search, then lease the peer port for TCP and uTP (UDP) under the name
//! [`DESCRIPTION`], so the router's mapping table says who holds it.

use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    time::Duration,
};

use tokio::{net::UdpSocket, sync::watch, time};
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::portmap::Proto;

/// The mapping description routers list next to the port.
pub(crate) const DESCRIPTION: &str = concat!("seedpipe/v", env!("CARGO_PKG_VERSION"));
const SSDP: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(239, 255, 255, 250)), 1900);
/// The services that map ports, best first.
const SERVICES: [&str; 3] = [
    "urn:schemas-upnp-org:service:WANIPConnection:2",
    "urn:schemas-upnp-org:service:WANIPConnection:1",
    "urn:schemas-upnp-org:service:WANPPPConnection:1",
];
/// How long to collect answers to a search: the `MX` asked for, after the last
/// of [`SEARCHES`] sent a second apart, as SSDP is lossy multicast.
const SEARCH_WAIT: Duration = Duration::from_secs(4);
const SEARCHES: u32 = 3;
/// The most devices asked for their description per search.
const MAX_DEVICES: usize = 8;
/// The lease asked for, renewed at half time.
const LEASE: u32 = 3600;
/// The first wait after a search that found no gateway, or gateways that
/// mapped nothing, doubled up to [`RETRY_AFTER`], unless the network changes.
const FIRST_RETRY: Duration = Duration::from_secs(60);
const RETRY_AFTER: Duration = Duration::from_secs(10 * 60);
const HTTP_TIMEOUT: Duration = Duration::from_secs(5);
/// How long deleting the mappings may take on shutdown or a network change.
const RELEASE_WAIT: Duration = Duration::from_secs(2);
/// The most of a device description read.
const MAX_DESCRIPTION: usize = 256 * 1024;
/// `ConflictInMappingEntry`: another host holds the port.
const CONFLICT: u16 = 718;
/// `OnlyPermanentLeasesSupported`: the router takes lease 0 only.
const ONLY_PERMANENT: u16 = 725;

/// Keep `port` mapped for TCP and uTP on every gateway that answers, as long
/// as the engine runs: renew at half the lease, search again on a network
/// change, and after a search or gateways that came to nothing, from
/// [`FIRST_RETRY`] up to [`RETRY_AFTER`]. The mappings are deleted on shutdown
/// and on a network change (our address may have changed under the same
/// router, and a stale entry would refuse the new one), best effort.
pub(crate) async fn run(port: u16, mut changes: watch::Receiver<()>, cancel: CancellationToken) {
    let http = match seedpipe_discovery::http_client()
        .no_proxy()
        .timeout(HTTP_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
    {
        Ok(http) => http,
        Err(error) => {
            tracing::warn!(%error, "UPnP port mapping not started");
            return;
        }
    };
    let mut gateways: Vec<Gateway> = Vec::new();
    let mut retry = FIRST_RETRY;
    loop {
        let renewed = tokio::select! {
            () = cancel.cancelled() => break,
            renewed = renew(&http, &mut gateways, port) => renewed,
        };
        let wait = if renewed {
            retry = FIRST_RETRY;
            Duration::from_secs(u64::from(LEASE / 2))
        } else {
            let wait = retry;
            retry = (retry * 2).min(RETRY_AFTER);
            wait
        };
        tokio::select! {
            () = cancel.cancelled() => break,
            changed = changes.changed() => {
                if changed.is_err() {
                    break;
                }
                // Another network may have another gateway, and another address for us.
                release(&http, &std::mem::take(&mut gateways), port).await;
                retry = FIRST_RETRY;
            }
            () = time::sleep(wait) => {}
        }
    }
    release(&http, &gateways, port).await;
}

/// Delete our mappings on `gateways`, best effort and briefly.
async fn release(http: &reqwest::Client, gateways: &[Gateway], port: u16) {
    if gateways.is_empty() {
        return;
    }
    let _ = time::timeout(
        RELEASE_WAIT,
        futures::future::join_all(gateways.iter().map(|gateway| async move {
            for proto in &gateway.mapped {
                let _ = gateway.delete(http, *proto, port).await;
            }
        })),
    )
    .await;
}

/// Map both protocols on each gateway, searching first when there is none;
/// whether any gateway mapped either. A gateway that mapped neither is dropped.
async fn renew(http: &reqwest::Client, gateways: &mut Vec<Gateway>, port: u16) -> bool {
    if gateways.is_empty() {
        *gateways = discover(http).await;
        if gateways.is_empty() {
            tracing::debug!("no UPnP gateway answered");
            return false;
        }
    }
    let mapped =
        futures::future::join_all(gateways.iter_mut().map(|gateway| map(http, gateway, port)))
            .await;
    let mut mapped = mapped.into_iter();
    gateways.retain(|_| mapped.next().unwrap_or(false));
    !gateways.is_empty()
}

/// Map both protocols on `gateway`; whether it mapped either.
async fn map(http: &reqwest::Client, gateway: &mut Gateway, port: u16) -> bool {
    let mut mapped = false;
    for proto in [Proto::Tcp, Proto::Udp] {
        match gateway.add(http, proto, port).await {
            Ok(()) => {
                tracing::debug!(control = %gateway.control, ?proto, port, lease = gateway.lease, "UPnP port mapped");
                if !gateway.mapped.contains(&proto) {
                    gateway.mapped.push(proto);
                }
                mapped = true;
            }
            Err(Fault::Code(CONFLICT)) => tracing::info!(
                control = %gateway.control,
                ?proto,
                port,
                "the router maps this port to another host already"
            ),
            Err(error) => {
                tracing::debug!(control = %gateway.control, ?proto, port, %error, "UPnP port mapping failed");
            }
        }
    }
    mapped
}

/// A gateway's port-mapping service, and our address as it sees us.
#[derive(Debug, PartialEq, Eq)]
struct Gateway {
    control: Url,
    service: &'static str,
    local: Ipv4Addr,
    /// [`LEASE`], or 0 once the router said it takes permanent leases only.
    lease: u32,
    /// The protocols this client mapped here: only those are deleted, as a
    /// deletion names no internal client and could take another host's entry.
    mapped: Vec<Proto>,
}

#[derive(Debug)]
enum Fault {
    /// A UPnP error code from a SOAP fault.
    Code(u16),
    Http(reqwest::Error),
    Status(reqwest::StatusCode),
}

impl std::fmt::Display for Fault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Code(code) => write!(f, "UPnP error {code}"),
            Self::Http(error) => write!(f, "{error}"),
            Self::Status(status) => write!(f, "HTTP {status}"),
        }
    }
}

impl Gateway {
    async fn add(&mut self, http: &reqwest::Client, proto: Proto, port: u16) -> Result<(), Fault> {
        let result = self
            .call(
                http,
                "AddPortMapping",
                &add_args(proto, port, self.local, self.lease),
            )
            .await;
        if matches!(result, Err(Fault::Code(ONLY_PERMANENT))) && self.lease != 0 {
            self.lease = 0;
            return self
                .call(
                    http,
                    "AddPortMapping",
                    &add_args(proto, port, self.local, 0),
                )
                .await;
        }
        result
    }

    async fn delete(&self, http: &reqwest::Client, proto: Proto, port: u16) -> Result<(), Fault> {
        let args = format!(
            "<NewRemoteHost></NewRemoteHost><NewExternalPort>{port}</NewExternalPort><NewProtocol>{}</NewProtocol>",
            name(proto)
        );
        self.call(http, "DeletePortMapping", &args).await
    }

    async fn call(&self, http: &reqwest::Client, action: &str, args: &str) -> Result<(), Fault> {
        let service = self.service;
        let body = format!(
            "<?xml version=\"1.0\"?>\r\n<s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" \
             s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\"><s:Body>\
             <u:{action} xmlns:u=\"{service}\">{args}</u:{action}></s:Body></s:Envelope>\r\n"
        );
        let response = http
            .post(self.control.clone())
            .header("Content-Type", "text/xml; charset=\"utf-8\"")
            .header("SOAPAction", format!("\"{service}#{action}\""))
            .body(body)
            .send()
            .await
            .map_err(Fault::Http)?;
        let status = response.status();
        if status.is_success() {
            return Ok(());
        }
        let text = response.text().await.unwrap_or_default();
        Err(fault_code(&text).map_or(Fault::Status(status), Fault::Code))
    }
}

fn name(proto: Proto) -> &'static str {
    match proto {
        Proto::Tcp => "TCP",
        Proto::Udp => "UDP",
    }
}

fn add_args(proto: Proto, port: u16, local: Ipv4Addr, lease: u32) -> String {
    format!(
        "<NewRemoteHost></NewRemoteHost><NewExternalPort>{port}</NewExternalPort>\
         <NewProtocol>{}</NewProtocol><NewInternalPort>{port}</NewInternalPort>\
         <NewInternalClient>{local}</NewInternalClient><NewEnabled>1</NewEnabled>\
         <NewPortMappingDescription>{DESCRIPTION}</NewPortMappingDescription>\
         <NewLeaseDuration>{lease}</NewLeaseDuration>",
        name(proto)
    )
}

/// Search the LAN for port-mapping services: every device that answers and
/// describes one, up to [`MAX_DEVICES`], one gateway per control URL.
async fn discover(http: &reqwest::Client) -> Vec<Gateway> {
    let Ok(socket) = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await else {
        return Vec::new();
    };
    let mut devices: Vec<(Url, Ipv4Addr)> = Vec::new();
    let mut buf = [0; 2048];
    let start = time::Instant::now();
    let deadline = start + SEARCH_WAIT;
    let mut sent = 0;
    let mut next_send = start;
    loop {
        tokio::select! {
            () = time::sleep_until(deadline) => break,
            () = time::sleep_until(next_send), if sent < SEARCHES => {
                for service in SERVICES {
                    let _ = socket.send_to(search(service).as_bytes(), SSDP).await;
                }
                sent += 1;
                next_send += Duration::from_secs(1);
            }
            received = socket.recv_from(&mut buf) => {
                let Ok((len, from)) = received else { continue };
                let IpAddr::V4(router) = from.ip() else { continue };
                let Some(location) = location(&buf[..len], router) else { continue };
                if devices.len() < MAX_DEVICES && !devices.iter().any(|(seen, _)| *seen == location) {
                    devices.push((location, router));
                }
            }
        }
    }
    let found =
        futures::future::join_all(devices.into_iter().map(|(location, router)| async move {
            let gateway = gateway_at(http, location.clone(), router).await;
            if gateway.is_none() {
                tracing::debug!(%location, "UPnP device offers no port mapping");
            }
            gateway
        }))
        .await;
    let mut gateways: Vec<Gateway> = Vec::new();
    for gateway in found.into_iter().flatten() {
        if !gateways.iter().any(|g| g.control == gateway.control) {
            gateways.push(gateway);
        }
    }
    gateways
}

fn search(service: &str) -> String {
    format!(
        "M-SEARCH * HTTP/1.1\r\nHOST: 239.255.255.250:1900\r\nMAN: \"ssdp:discover\"\r\n\
         MX: 2\r\nST: {service}\r\nUSER-AGENT: {}/1.0 UPnP/1.1 {DESCRIPTION}\r\n\r\n",
        std::env::consts::OS
    )
}

async fn gateway_at(http: &reqwest::Client, location: Url, router: Ipv4Addr) -> Option<Gateway> {
    let mut response = http.get(location.clone()).send().await.ok()?;
    if !response.status().is_success() {
        return None;
    }
    let mut xml = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if xml.len() + chunk.len() > MAX_DESCRIPTION {
            return None;
        }
        xml.extend_from_slice(&chunk);
    }
    let (service, control) = control_url(&location, &String::from_utf8_lossy(&xml))?;
    let IpAddr::V4(local) = crate::network::route(SocketAddr::new(router.into(), 1900)).await?
    else {
        return None;
    };
    Some(Gateway {
        control,
        service,
        local,
        lease: LEASE,
        mapped: Vec::new(),
    })
}

/// The `LOCATION` of a search answer from `router`: an `http` URL on the
/// router itself, so a LAN host cannot send us elsewhere.
fn location(answer: &[u8], router: Ipv4Addr) -> Option<Url> {
    let text = std::str::from_utf8(answer).ok()?;
    let mut lines = text.lines();
    let status = lines.next()?;
    if !status.starts_with("HTTP/1.") || status.split_whitespace().nth(1) != Some("200") {
        return None;
    }
    let value = lines.find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.trim()
            .eq_ignore_ascii_case("location")
            .then(|| value.trim())
    })?;
    let url = Url::parse(value).ok()?;
    on_router(&url, router).then_some(url)
}

fn on_router(url: &Url, router: Ipv4Addr) -> bool {
    url.scheme() == "http" && url.host() == Some(url::Host::Ipv4(router))
}

/// The best port-mapping service in a device description and its control URL.
/// Only control URLs on the device that described them count.
fn control_url(location: &Url, xml: &str) -> Option<(&'static str, Url)> {
    let base = elements(xml, "URLBase")
        .next()
        .map(unescape)
        .filter(|base| !base.trim().is_empty())
        .and_then(|base| Url::parse(base.trim()).ok())
        .unwrap_or_else(|| location.clone());
    let (rank, control) = elements(xml, "service")
        .filter_map(|service| {
            let kind = unescape(elements(service, "serviceType").next()?);
            let rank = SERVICES.iter().position(|s| *s == kind.trim())?;
            let path = elements(service, "controlURL").next()?;
            let control = base.join(unescape(path).trim()).ok()?;
            (control.scheme() == "http" && control.host() == location.host())
                .then_some((rank, control))
        })
        .min_by_key(|(rank, _)| *rank)?;
    Some((SERVICES[rank], control))
}

/// The UPnP error code of a SOAP fault.
fn fault_code(xml: &str) -> Option<u16> {
    elements(xml, "errorCode").next()?.trim().parse().ok()
}

/// The contents of each `<tag>…</tag>` in `xml`, in order; enough for device
/// descriptions and SOAP faults, which nest no element in one of its own name.
fn elements<'a>(xml: &'a str, tag: &'a str) -> impl Iterator<Item = &'a str> + 'a {
    let mut rest = xml;
    std::iter::from_fn(move || {
        loop {
            let at = rest.find('<')?;
            rest = &rest[at + 1..];
            let Some(after) = rest.strip_prefix(tag) else {
                continue;
            };
            let open_end = match after.chars().next()? {
                '>' => 0,
                c if c.is_ascii_whitespace() => after.find('>')?,
                _ => continue,
            };
            if after[..open_end].ends_with('/') {
                continue;
            }
            let body = &after[open_end + 1..];
            let close = format!("</{tag}>");
            let end = body.find(&close)?;
            rest = &body[end + close.len()..];
            return Some(&body[..end]);
        }
    })
}

fn unescape(text: &str) -> std::borrow::Cow<'_, str> {
    if !text.contains('&') {
        return text.into();
    }
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
        .into()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const ROUTER: Ipv4Addr = Ipv4Addr::new(192, 168, 1, 1);

    #[test]
    fn description_names_seedpipe_and_its_version() {
        assert_eq!(
            DESCRIPTION,
            format!("seedpipe/v{}", env!("CARGO_PKG_VERSION"))
        );
        let args = add_args(Proto::Udp, 6881, Ipv4Addr::new(192, 168, 1, 20), LEASE);
        assert!(args.contains(&format!(
            "<NewPortMappingDescription>{DESCRIPTION}</NewPortMappingDescription>"
        )));
        assert!(args.contains("<NewProtocol>UDP</NewProtocol>"));
        assert!(args.contains("<NewInternalClient>192.168.1.20</NewInternalClient>"));
        assert!(args.contains("<NewLeaseDuration>3600</NewLeaseDuration>"));
        assert!(search(SERVICES[1]).contains(&format!("UPnP/1.1 {DESCRIPTION}\r\n")));
    }

    #[test]
    fn search_answers_lead_only_to_the_router() {
        let answer = b"HTTP/1.1 200 OK\r\nCACHE-CONTROL: max-age=120\r\nLocation: http://192.168.1.1:5000/rootDesc.xml\r\nST: x\r\n\r\n";
        assert_eq!(
            location(answer, ROUTER).unwrap().as_str(),
            "http://192.168.1.1:5000/rootDesc.xml"
        );
        assert_eq!(location(answer, Ipv4Addr::new(192, 168, 1, 2)), None);
        let elsewhere = b"HTTP/1.1 200 OK\r\nLOCATION: http://10.0.0.1/desc.xml\r\n\r\n";
        assert_eq!(location(elsewhere, ROUTER), None);
        let https = b"HTTP/1.1 200 OK\r\nLOCATION: https://192.168.1.1/desc.xml\r\n\r\n";
        assert_eq!(location(https, ROUTER), None);
        let notify = b"NOTIFY * HTTP/1.1\r\nLOCATION: http://192.168.1.1/desc.xml\r\n\r\n";
        assert_eq!(location(notify, ROUTER), None);
    }

    #[test]
    fn the_best_mapping_service_is_chosen() {
        let location = Url::parse("http://192.168.1.1:5000/rootDesc.xml").unwrap();
        let xml = r#"<?xml version="1.0"?><root xmlns="urn:schemas-upnp-org:device-1-0">
            <device><serviceList>
              <service><serviceType>urn:schemas-upnp-org:service:Layer3Forwarding:1</serviceType>
                <controlURL>/ctl/L3F</controlURL></service>
            </serviceList><deviceList><device><deviceList><device><serviceList>
              <service><serviceType>urn:schemas-upnp-org:service:WANPPPConnection:1</serviceType>
                <controlURL>/ctl/PPP</controlURL></service>
              <service>
                <serviceType> urn:schemas-upnp-org:service:WANIPConnection:1 </serviceType>
                <SCPDURL>/WANIPCn.xml</SCPDURL>
                <controlURL>/ctl/IPConn?a=1&amp;b=2</controlURL>
              </service>
            </serviceList></device></deviceList></device></deviceList></device></root>"#;
        let (service, control) = control_url(&location, xml).unwrap();
        assert_eq!(service, SERVICES[1]);
        assert_eq!(
            control.as_str(),
            "http://192.168.1.1:5000/ctl/IPConn?a=1&b=2"
        );

        let based = xml.replacen(
            "<device>",
            "<URLBase>http://192.168.1.1:6000/</URLBase><device>",
            1,
        );
        assert_eq!(
            control_url(&location, &based).unwrap().1.as_str(),
            "http://192.168.1.1:6000/ctl/IPConn?a=1&b=2"
        );
        let away = xml.replace("/ctl/IPConn?a=1&amp;b=2", "http://203.0.113.9/ctl");
        assert_eq!(
            control_url(&location, &away).unwrap().1.as_str(),
            "http://192.168.1.1:5000/ctl/PPP"
        );
        let none = r#"<root><device><serviceList><service><serviceType>urn:schemas-upnp-org:service:Layer3Forwarding:1</serviceType><controlURL>/x</controlURL></service></serviceList></device></root>"#;
        assert_eq!(control_url(&location, none), None);
    }

    #[test]
    fn soap_faults_give_their_code() {
        let fault = r#"<s:Envelope><s:Body><s:Fault><faultcode>s:Client</faultcode><detail>
            <UPnPError xmlns="urn:schemas-upnp-org:control-1-0"><errorCode>725</errorCode>
            <errorDescription>OnlyPermanentLeasesSupported</errorDescription></UPnPError></detail></s:Fault></s:Body></s:Envelope>"#;
        assert_eq!(fault_code(fault), Some(ONLY_PERMANENT));
        assert_eq!(fault_code("<html>oops</html>"), None);
        assert_eq!(
            elements("<a/><a x=\"1\">one</a><ab>no</ab><a>two</a>", "a").collect::<Vec<_>>(),
            ["one", "two"]
        );
    }

    /// A router that answers each control request in turn with `replies`
    /// (status, body) and returns the requests it got.
    async fn router(
        replies: Vec<(u16, &'static str)>,
    ) -> (Url, tokio::task::JoinHandle<Vec<String>>) {
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let url = Url::parse(&format!("http://{}/ctl", listener.local_addr().unwrap())).unwrap();
        let task = tokio::spawn(async move {
            let mut requests = Vec::new();
            for (status, body) in replies {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                let mut buf = [0; 4096];
                loop {
                    let n = stream.read(&mut buf).await.unwrap();
                    request.extend_from_slice(&buf[..n]);
                    let text = String::from_utf8_lossy(&request);
                    if let Some(head) = text.find("\r\n\r\n") {
                        let length = text[..head]
                            .lines()
                            .find_map(|l| {
                                l.to_ascii_lowercase()
                                    .strip_prefix("content-length:")
                                    .map(|v| v.trim().parse::<usize>().unwrap())
                            })
                            .unwrap_or(0);
                        if request.len() >= head + 4 + length {
                            break;
                        }
                    }
                }
                requests.push(String::from_utf8(request).unwrap());
                let reply = format!(
                    "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(reply.as_bytes()).await.unwrap();
            }
            requests
        });
        (url, task)
    }

    #[tokio::test]
    async fn both_protocols_are_mapped_and_permanent_leases_taken() {
        let fault = "<s:Envelope><s:Body><s:Fault><detail><UPnPError><errorCode>725</errorCode></UPnPError></detail></s:Fault></s:Body></s:Envelope>";
        let (control, task) = router(vec![
            (500, fault),
            (200, ""),
            (200, ""),
            (200, ""),
            (200, ""),
        ])
        .await;
        let http = seedpipe_discovery::http_client()
            .no_proxy()
            .build()
            .unwrap();
        let mut gateways = vec![Gateway {
            control,
            service: SERVICES[1],
            local: Ipv4Addr::new(192, 168, 1, 20),
            lease: LEASE,
            mapped: Vec::new(),
        }];
        assert!(renew(&http, &mut gateways, 6881).await);
        let gateway = gateways.pop().unwrap();
        assert_eq!(gateway.lease, 0);
        for proto in [Proto::Tcp, Proto::Udp] {
            gateway.delete(&http, proto, 6881).await.unwrap();
        }
        let requests = task.await.unwrap();
        assert!(requests[0].contains("<NewLeaseDuration>3600</NewLeaseDuration>"));
        for (request, proto) in requests[1..3].iter().zip(["TCP", "UDP"]) {
            assert!(request.to_ascii_lowercase().contains(
                "soapaction: \"urn:schemas-upnp-org:service:wanipconnection:1#addportmapping\""
            ));
            assert!(request.contains(&format!("<NewProtocol>{proto}</NewProtocol>")));
            assert!(request.contains("<NewLeaseDuration>0</NewLeaseDuration>"));
            assert!(request.contains(DESCRIPTION));
        }
        assert!(
            requests[3].contains("#DeletePortMapping")
                && requests[3].contains("<NewProtocol>TCP</NewProtocol>")
        );
        assert!(requests[4].contains("<NewProtocol>UDP</NewProtocol>"));
    }

    #[tokio::test]
    async fn a_gateway_that_maps_nothing_is_dropped() {
        let fault = "<errorCode>718</errorCode>";
        let (control, task) = router(vec![(500, fault), (500, fault)]).await;
        let http = seedpipe_discovery::http_client()
            .no_proxy()
            .build()
            .unwrap();
        let mut gateways = vec![Gateway {
            control,
            service: SERVICES[0],
            local: Ipv4Addr::new(192, 168, 1, 20),
            lease: LEASE,
            mapped: Vec::new(),
        }];
        assert!(!renew(&http, &mut gateways, 6881).await);
        assert!(gateways.is_empty());
        assert_eq!(task.await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn every_gateway_is_mapped_and_only_working_ones_kept() {
        let refusal = "<errorCode>501</errorCode>";
        let (good, good_task) = router(vec![(200, ""), (200, "")]).await;
        let (bad, bad_task) = router(vec![(500, refusal), (500, refusal)]).await;
        let http = seedpipe_discovery::http_client()
            .no_proxy()
            .build()
            .unwrap();
        let gateway = |control| Gateway {
            control,
            service: SERVICES[1],
            local: Ipv4Addr::new(192, 168, 1, 20),
            lease: LEASE,
            mapped: Vec::new(),
        };
        let mut gateways = vec![gateway(bad), gateway(good.clone())];
        assert!(renew(&http, &mut gateways, 6881).await);
        let mut kept = gateway(good);
        kept.mapped = vec![Proto::Tcp, Proto::Udp];
        assert_eq!(gateways, [kept]);
        assert_eq!(good_task.await.unwrap().len(), 2);
        assert_eq!(bad_task.await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn only_our_own_mappings_are_released() {
        let conflict = "<errorCode>718</errorCode>";
        // TCP is another host's, UDP is mapped; then only UDP is deleted.
        let (control, task) = router(vec![(500, conflict), (200, ""), (200, "")]).await;
        let http = seedpipe_discovery::http_client()
            .no_proxy()
            .build()
            .unwrap();
        let mut gateways = vec![Gateway {
            control,
            service: SERVICES[1],
            local: Ipv4Addr::new(192, 168, 1, 20),
            lease: LEASE,
            mapped: Vec::new(),
        }];
        assert!(renew(&http, &mut gateways, 6881).await);
        assert_eq!(gateways[0].mapped, [Proto::Udp]);
        release(&http, &gateways, 6881).await;
        let requests = task.await.unwrap();
        assert_eq!(requests.len(), 3);
        assert!(requests[2].contains("#DeletePortMapping"));
        assert!(requests[2].contains("<NewProtocol>UDP</NewProtocol>"));
    }
}
