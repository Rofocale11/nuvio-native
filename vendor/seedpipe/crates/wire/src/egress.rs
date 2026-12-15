//! Where peer traffic may leave this host (the `proxy` feature): one network
//! interface, one local address, or a SOCKS5 proxy. Each is a kill switch:
//! when the interface, address or proxy is unavailable, the connection fails
//! instead of leaving another way.

use std::{
    fmt, io,
    net::{IpAddr, SocketAddr},
};

use librqbit_dualstack_sockets::BindDevice;
use socket2::SockRef;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpSocket, TcpStream},
};

use crate::{BoxConn, ConnectFuture, Transport, net::socket_error};

/// How peer (and tracker) traffic leaves this host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Egress {
    /// Only through this network interface, such as a VPN's `tun0`. Not
    /// supported on Windows.
    Interface(String),
    /// Only from this local address.
    Address(IpAddr),
    /// Only through this SOCKS5 proxy, TCP alone.
    Socks5(Socks5Proxy),
}

impl fmt::Display for Egress {
    /// Without the proxy's credentials.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Interface(name) => write!(f, "interface {name}"),
            Self::Address(ip) => write!(f, "address {ip}"),
            Self::Socks5(proxy) => write!(f, "SOCKS5 proxy {}:{}", proxy.host, proxy.port),
        }
    }
}

impl Egress {
    /// The interface outgoing sockets bind to, resolved now so a VPN that
    /// came back with a new index is found. An error when it does not exist.
    pub fn device(&self) -> io::Result<Option<BindDevice>> {
        match self {
            Self::Interface(name) => BindDevice::new_from_name(name).map(Some).map_err(|error| {
                io::Error::new(
                    io::ErrorKind::AddrNotAvailable,
                    format!("network interface {name}: {}", socket_error(error)),
                )
            }),
            Self::Address(_) | Self::Socks5(_) => Ok(None),
        }
    }
}

/// A SOCKS5 proxy (RFC 1928), with username and password (RFC 1929) when set.
#[derive(Clone, PartialEq, Eq)]
pub struct Socks5Proxy {
    pub host: String,
    pub port: u16,
    pub auth: Option<(String, String)>,
}

impl fmt::Debug for Socks5Proxy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Socks5Proxy")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("auth", &self.auth.as_ref().map(|_| "<set>"))
            .finish()
    }
}

impl Socks5Proxy {
    /// `socks5://[user:password@]host[:port]` (`socks5h://` too; host names
    /// are always resolved by the proxy). The port defaults to 1080.
    pub fn parse(text: &str) -> Result<Self, String> {
        let bad = || format!("proxy {text:?}: expected socks5://[user:password@]host[:port]");
        let rest = text
            .strip_prefix("socks5://")
            .or_else(|| text.strip_prefix("socks5h://"))
            .ok_or_else(bad)?
            .trim_end_matches('/');
        let (auth, host_port) = match rest.rsplit_once('@') {
            Some((auth, host_port)) => {
                let (user, password) = auth.split_once(':').ok_or_else(bad)?;
                let decode = |part: &str| percent_decode(part).ok_or_else(bad);
                (Some((decode(user)?, decode(password)?)), host_port)
            }
            None => (None, rest),
        };
        let port = |text: Option<&str>| match text {
            None => Ok(1080),
            Some(port) => port.parse::<u16>().map_err(|_| bad()),
        };
        let (host, port) = if let Some(bracketed) = host_port.strip_prefix('[') {
            let (host, rest) = bracketed.split_once(']').ok_or_else(bad)?;
            let rest = match rest {
                "" => None,
                rest => Some(rest.strip_prefix(':').ok_or_else(bad)?),
            };
            (host, port(rest)?)
        } else {
            match host_port.split_once(':') {
                Some((host, rest)) if !rest.contains(':') => (host, port(Some(rest))?),
                Some(_) => return Err(bad()),
                None => (host_port, 1080),
            }
        };
        if host.is_empty() || port == 0 {
            return Err(bad());
        }
        if auth
            .as_ref()
            .is_some_and(|(user, password)| user.len() > 255 || password.len() > 255)
        {
            return Err(format!(
                "proxy {text:?}: user and password must be at most 255 bytes"
            ));
        }
        Ok(Self {
            host: host.to_owned(),
            port,
            auth,
        })
    }

    /// The URL for an HTTP client: `socks5h`, so the proxy resolves tracker
    /// host names and no DNS query leaves outside it.
    pub fn client_url(&self) -> String {
        let host = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        match &self.auth {
            Some((user, password)) => format!(
                "socks5h://{}:{}@{host}:{}",
                percent_encode(user),
                percent_encode(password),
                self.port
            ),
            None => format!("socks5h://{host}:{}", self.port),
        }
    }

    /// A TCP connection to `target` through the proxy.
    pub async fn connect(&self, target: SocketAddr) -> io::Result<TcpStream> {
        let mut stream = TcpStream::connect((self.host.as_str(), self.port)).await?;
        socks5_handshake(&mut stream, target, self.auth.as_ref()).await?;
        Ok(stream)
    }
}

fn percent_decode(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = std::str::from_utf8(bytes.get(i + 1..i + 3)?).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn percent_encode(text: &str) -> String {
    text.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                char::from(b).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

fn proxy_error(message: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::ConnectionRefused,
        format!("SOCKS5 proxy: {message}"),
    )
}

/// RFC 1928 CONNECT on `stream`, with RFC 1929 credentials when given.
async fn socks5_handshake(
    stream: &mut TcpStream,
    target: SocketAddr,
    auth: Option<&(String, String)>,
) -> io::Result<()> {
    let method = if auth.is_some() { 2 } else { 0 };
    stream.write_all(&[5, 1, method]).await?;
    let mut reply = [0; 2];
    stream.read_exact(&mut reply).await?;
    if reply[0] != 5 || reply[1] != method {
        return Err(proxy_error("refused our authentication method"));
    }
    if let Some((user, password)) = auth {
        let mut request = vec![1, user.len() as u8];
        request.extend_from_slice(user.as_bytes());
        request.push(password.len() as u8);
        request.extend_from_slice(password.as_bytes());
        stream.write_all(&request).await?;
        stream.read_exact(&mut reply).await?;
        if reply[1] != 0 {
            return Err(proxy_error("wrong user or password"));
        }
    }
    let mut request = vec![5, 1, 0];
    match target.ip() {
        IpAddr::V4(ip) => {
            request.push(1);
            request.extend_from_slice(&ip.octets());
        }
        IpAddr::V6(ip) => {
            request.push(4);
            request.extend_from_slice(&ip.octets());
        }
    }
    request.extend_from_slice(&target.port().to_be_bytes());
    stream.write_all(&request).await?;
    let mut head = [0; 4];
    stream.read_exact(&mut head).await?;
    if head[0] != 5 {
        return Err(proxy_error("not a SOCKS5 answer"));
    }
    if head[1] != 0 {
        return Err(proxy_error(match head[1] {
            2 => "connection not allowed by its rules",
            3 => "network unreachable",
            4 => "host unreachable",
            5 => "connection refused by the peer",
            6 => "TTL expired",
            _ => "connect failed",
        }));
    }
    // The bound address, which we do not need.
    let skip = match head[3] {
        1 => 4,
        4 => 16,
        3 => usize::from(stream.read_u8().await?),
        _ => return Err(proxy_error("bad address type")),
    };
    let mut bound = [0; 255 + 2];
    stream.read_exact(&mut bound[..skip + 2]).await?;
    Ok(())
}

/// TCP to peers by way of an [`Egress`].
pub struct EgressTransport(pub Egress);

impl Transport for EgressTransport {
    fn connect(&self, addr: SocketAddr) -> ConnectFuture<'_> {
        Box::pin(async move {
            let stream = match &self.0 {
                Egress::Socks5(proxy) => proxy.connect(addr).await?,
                egress @ Egress::Interface(_) => {
                    let socket = tcp_socket(addr)?;
                    if let Some(device) = egress.device()? {
                        device
                            .bind_sref(&SockRef::from(&socket), addr.is_ipv6())
                            .map_err(socket_error)?;
                    }
                    socket.connect(addr).await?
                }
                Egress::Address(ip) => {
                    if ip.is_ipv4() != addr.is_ipv4() {
                        return Err(io::Error::new(
                            io::ErrorKind::AddrNotAvailable,
                            format!("bound to {ip}: cannot reach {addr}"),
                        ));
                    }
                    let socket = tcp_socket(addr)?;
                    socket.bind(SocketAddr::new(*ip, 0))?;
                    socket.connect(addr).await?
                }
            };
            Ok(Box::new(stream) as BoxConn)
        })
    }
}

fn tcp_socket(addr: SocketAddr) -> io::Result<TcpSocket> {
    if addr.is_ipv4() {
        TcpSocket::new_v4()
    } else {
        TcpSocket::new_v6()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[test]
    fn proxy_urls_parse_and_hide_their_credentials() {
        let proxy = Socks5Proxy::parse("socks5://me:p%40ss@127.0.0.1:9050").unwrap();
        assert_eq!(proxy.host, "127.0.0.1");
        assert_eq!(proxy.port, 9050);
        assert_eq!(proxy.auth, Some(("me".into(), "p@ss".into())));
        assert_eq!(proxy.client_url(), "socks5h://me:p%40ss@127.0.0.1:9050");
        assert!(!format!("{proxy:?}").contains("p@ss"));
        assert_eq!(
            Egress::Socks5(proxy).to_string(),
            "SOCKS5 proxy 127.0.0.1:9050"
        );
        let v6 = Socks5Proxy::parse("socks5h://[::1]").unwrap();
        assert_eq!((v6.host.as_str(), v6.port), ("::1", 1080));
        assert_eq!(v6.client_url(), "socks5h://[::1]:1080");
        assert!(Socks5Proxy::parse("http://127.0.0.1:8080").is_err());
        assert!(Socks5Proxy::parse("socks5://host:notaport").is_err());
        assert!(Socks5Proxy::parse("socks5://user@host").is_err());
    }

    /// A minimal SOCKS5 server: checks the credentials and CONNECT request,
    /// then relays to the target.
    async fn proxy_once(listener: TcpListener, expect: SocketAddr) {
        let (mut client, _) = listener.accept().await.unwrap();
        let mut greeting = [0; 3];
        client.read_exact(&mut greeting).await.unwrap();
        assert_eq!(greeting, [5, 1, 2]);
        client.write_all(&[5, 2]).await.unwrap();
        let mut auth = [0; 9];
        client.read_exact(&mut auth).await.unwrap();
        assert_eq!(&auth, b"\x01\x02me\x04pass");
        client.write_all(&[1, 0]).await.unwrap();
        let mut request = [0; 10];
        client.read_exact(&mut request).await.unwrap();
        assert_eq!(&request[..4], &[5, 1, 0, 1]);
        let IpAddr::V4(ip) = expect.ip() else {
            unreachable!()
        };
        assert_eq!(&request[4..8], &ip.octets());
        assert_eq!(&request[8..], &expect.port().to_be_bytes());
        let mut target = TcpStream::connect(expect).await.unwrap();
        client
            .write_all(&[5, 0, 0, 3, 4, b'h', b'o', b's', b't', 0, 1])
            .await
            .unwrap();
        tokio::io::copy_bidirectional(&mut client, &mut target)
            .await
            .ok();
    }

    #[tokio::test]
    async fn peers_are_reached_through_the_proxy() {
        let peer = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target = peer.local_addr().unwrap();
        let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("socks5://me:pass@{}", proxy.local_addr().unwrap());
        tokio::spawn(proxy_once(proxy, target));
        let transport = EgressTransport(Egress::Socks5(Socks5Proxy::parse(&url).unwrap()));
        let mut conn = transport.connect(target).await.unwrap();
        let (mut accepted, _) = peer.accept().await.unwrap();
        conn.write_all(b"ping").await.unwrap();
        let mut got = [0; 4];
        accepted.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"ping");
    }

    /// The kill switch: a proxy that is down means no connection, not a
    /// direct one.
    #[tokio::test]
    async fn a_proxy_that_is_down_fails_the_dial() {
        let peer = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target = peer.local_addr().unwrap();
        let closed = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("socks5://{}", closed.local_addr().unwrap());
        drop(closed);
        let transport = EgressTransport(Egress::Socks5(Socks5Proxy::parse(&url).unwrap()));
        assert!(transport.connect(target).await.is_err());
        let accepted =
            tokio::time::timeout(std::time::Duration::from_millis(200), peer.accept()).await;
        assert!(accepted.is_err(), "nothing reached the peer directly");
    }

    #[tokio::test]
    async fn a_missing_interface_or_foreign_address_fails_the_dial() {
        let peer = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target = peer.local_addr().unwrap();
        let missing = EgressTransport(Egress::Interface("seedpipe-none0".into()));
        assert!(missing.connect(target).await.is_err());
        // TEST-NET-1 is not on this host.
        let foreign = EgressTransport(Egress::Address([192, 0, 2, 1].into()));
        assert!(foreign.connect(target).await.is_err());
        let v6 = EgressTransport(Egress::Address(std::net::Ipv6Addr::LOCALHOST.into()));
        assert!(
            v6.connect(target).await.is_err(),
            "no IPv4 from an IPv6 address"
        );
        let accepted =
            tokio::time::timeout(std::time::Duration::from_millis(200), peer.accept()).await;
        assert!(accepted.is_err(), "nothing reached the peer");
        let bound = EgressTransport(Egress::Address([127, 0, 0, 1].into()));
        assert!(bound.connect(target).await.is_ok());
    }
}
