//! The service behind a bridge, on this machine's loopback.

use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream};
use std::time::{Duration, Instant};

use crate::ledger::HostHeader;

/// Where a service may listen, in the order it is tried.
pub const LOOPBACK: [IpAddr; 2] = [
    IpAddr::V4(Ipv4Addr::LOCALHOST),
    IpAddr::V6(Ipv6Addr::LOCALHOST),
];

const CONNECT: Duration = Duration::from_secs(2);
/// How long a service may take to say what it makes of a `Host`.
const ANSWER: Duration = Duration::from_secs(2);
/// Enough for a status line.
const HEAD_BYTES: usize = 64;

/// Where the service on `port` answers, if it does.
pub fn find(port: u16) -> Option<SocketAddr> {
    LOOPBACK
        .into_iter()
        .map(|ip| SocketAddr::new(ip, port))
        .find(|address| TcpStream::connect_timeout(address, CONNECT).is_ok())
}

/// The `Host` that `service` answers to. Development servers refuse one they don't know, so as
/// not to be taken in by a page that points its own name at them.
pub fn host_header(service: SocketAddr) -> HostHeader {
    let refuses =
        |host: &str| status(service, host).map(|status| matches!(status, 400 | 403 | 421));
    let local = format!("localhost:{}", service.port());
    match refuses("bridge.invalid") == Some(true) && refuses(&local) == Some(false) {
        true => HostHeader::Local,
        false => HostHeader::Public,
    }
}

/// The status `service` answers a request for `host` with, if it speaks HTTP and is quick.
fn status(service: SocketAddr, host: &str) -> Option<u16> {
    let deadline = Instant::now() + ANSWER;
    let left = || {
        let left = deadline.saturating_duration_since(Instant::now());
        (!left.is_zero()).then_some(left)
    };
    let mut stream = TcpStream::connect_timeout(&service, left()?).ok()?;
    let request = format!(
        "GET / HTTP/1.1\r\nHost: {host}\r\nUser-Agent: bifrost\r\nAccept: */*\r\n\
         Connection: close\r\n\r\n"
    );
    stream.write_all(request.as_bytes()).ok()?;
    let mut head = [0; HEAD_BYTES];
    let mut length = 0;
    while length < HEAD_BYTES && !head[..length].contains(&b'\n') {
        stream.set_read_timeout(Some(left()?)).ok()?;
        match stream.read(&mut head[length..]).ok()? {
            0 => break,
            read => length += read,
        }
    }
    let line = std::str::from_utf8(&head[..length]).ok()?;
    let mut words = line.split(' ');
    words.next().filter(|word| word.starts_with("HTTP/"))?;
    words.next()?.trim_end().parse().ok()
}
