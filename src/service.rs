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
/// The longest head of an answer that is read, which is plenty.
const HEAD_BYTES: usize = 16 * 1024;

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
///
/// Asks for the head alone and reads all of it: a service whose answer is cut off logs an error.
fn status(service: SocketAddr, host: &str) -> Option<u16> {
    let deadline = Instant::now() + ANSWER;
    let left = || {
        let left = deadline.saturating_duration_since(Instant::now());
        (!left.is_zero()).then_some(left)
    };
    let mut stream = TcpStream::connect_timeout(&service, left()?).ok()?;
    let request = format!(
        "HEAD / HTTP/1.1\r\nHost: {host}\r\nUser-Agent: bifrost\r\nAccept: */*\r\n\
         Connection: close\r\n\r\n"
    );
    stream.write_all(request.as_bytes()).ok()?;
    let mut head = Vec::new();
    let mut part = [0; 1024];
    while head.len() < HEAD_BYTES && !head.windows(4).any(|end| end == b"\r\n\r\n") {
        stream.set_read_timeout(Some(left()?)).ok()?;
        match stream.read(&mut part).ok()? {
            0 => break,
            read => head.extend_from_slice(&part[..read]),
        }
    }
    let line = head.split(|byte| *byte == b'\n').next()?;
    let mut words = std::str::from_utf8(line).ok()?.split(' ');
    words.next().filter(|word| word.starts_with("HTTP/"))?;
    words.next()?.trim_end().parse().ok()
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;
    use std::thread;

    use super::*;

    /// A service that answers each of its visitors in two parts, and what it saw of them.
    fn serve(
        answer: impl Fn(&str) -> &'static str + Send + 'static,
    ) -> (SocketAddr, thread::JoinHandle<Vec<std::io::Result<usize>>>) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let visits = thread::spawn(move || {
            let visit = |_| {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = [0; 1024];
                let length = stream.read(&mut request).unwrap();
                let request = std::str::from_utf8(&request[..length]).unwrap();
                write!(stream, "HTTP/1.1 {}\r\n", answer(request)).unwrap();
                thread::sleep(Duration::from_millis(50));
                write!(stream, "Server: test\r\n\r\n").unwrap();
                stream.read(&mut [0; 16])
            };
            (0..2).map(visit).collect()
        });
        (address, visits)
    }

    #[test]
    fn a_service_that_knows_only_localhost_gets_that_host() {
        let (service, visits) = serve(|request| match request.contains("Host: localhost:") {
            true => "200 OK",
            false => "403 Forbidden",
        });
        assert_eq!(host_header(service), HostHeader::Local);
        // each connection ended in order, and none was reset
        for end in visits.join().unwrap() {
            assert_eq!(end.unwrap(), 0);
        }
    }

    #[test]
    fn a_service_that_refuses_everybody_keeps_the_public_host() {
        let (service, _) = serve(|_| "403 Forbidden");
        assert_eq!(host_header(service), HostHeader::Public);
    }
}
