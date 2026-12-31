//! The near end of a bridge: takes the proxy's connections on this machine's tailnet address, and
//! carries them to a port of its loopback or answers them with files. It lives as long as the
//! bridge.

use std::convert::Infallible;
use std::future::pending;
use std::io::{self, BufRead, BufReader, Write};
use std::net::{
    IpAddr, SocketAddr, TcpListener as StdListener, TcpStream as StdStream, ToSocketAddrs,
};
use std::process::{Command, Stdio};
use std::time::Duration;

use axum::serve::Listener;
use futures_util::FutureExt;
use jiff::Timestamp;
use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
use serde::{Deserialize, Serialize};
use tokio::io::copy_bidirectional;
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout};

use crate::api;
use crate::client::{CONNECT, Client, Failure};
use crate::config::{KeeperUrl, Ports};
use crate::files;
use crate::ledger::{HostHeader, Place};
use crate::name::Name;
use crate::random;
use crate::service::LOOPBACK;

/// How often a relay asks whether its bridge is still open.
const BEAT: Duration = Duration::from_secs(5);

/// How long the keeper has to say that a lease goes on, once it seems over here.
const LAST_CALL: Duration = Duration::from_secs(1);

/// The hidden command a detached relay runs as.
pub const COMMAND: &str = "relay";

/// A bridge to open.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Order {
    pub keeper: KeeperUrl,
    pub ports: Ports,
    pub place: Place,
    pub name: Option<Name>,
    pub seconds: Option<u64>,
    pub password: bool,
    pub host: HostHeader,
    pub only: Option<api::Only>,
}

/// How a relay's bridge ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ended {
    /// It was closed, or has another relay.
    Closed,
    /// Its lease is over.
    Over,
}

/// This machine and the keeper, by the addresses they have for each other.
#[derive(Clone, Copy, Debug)]
pub struct Path {
    pub here: IpAddr,
    pub keeper: SocketAddr,
}

/// Connects to the keeper to learn the way to it.
pub fn path(keeper: &KeeperUrl) -> Result<Path, Failure> {
    let failure = |error: io::Error| Failure::Unreachable {
        keeper: keeper.to_string(),
        error: error.to_string(),
    };
    let mut last = io::Error::from(io::ErrorKind::HostUnreachable);
    for address in keeper.target().to_socket_addrs().map_err(failure)? {
        match StdStream::connect_timeout(&address, CONNECT) {
            Ok(stream) => {
                return Ok(Path {
                    here: stream.local_addr().map_err(failure)?.ip(),
                    keeper: address,
                });
            }
            Err(error) => last = error,
        }
    }
    Err(failure(last))
}

/// Listens on a free port out of `ports`, a random one so that an old bridge seldom finds a new
/// relay where its own was.
pub fn listen(ip: IpAddr, ports: Ports) -> Result<StdListener, String> {
    let mut left = ports.all();
    let mut last = None;
    while !left.is_empty() {
        let indices: Vec<usize> = (0..left.len()).collect();
        let port = left.swap_remove(random::pick(&indices)?);
        match StdListener::bind((ip, port)) {
            Ok(listener) => return Ok(listener),
            Err(error) => last = Some(error),
        }
    }
    let error = last.map(|error| error.to_string()).unwrap_or_default();
    Err(format!(
        "no relay can listen on {ip} on any port of {ports}: {error}. close a bridge of this \
         machine, or set relay-ports to other ports"
    ))
}

/// A relay at work for a bridge.
pub struct Relay {
    arrivals: Arrivals,
    lease: Lease,
    place: Place,
}

/// The connections that come over the bridge.
struct Arrivals {
    listener: TcpListener,
    /// The one machine they come from.
    keeper: IpAddr,
}

/// The time a relay has for its bridge.
struct Lease {
    /// Speaks to the keeper by the address the relay found it at, so that the keeper sees the
    /// same address of this machine each time.
    client: Client,
    name: Name,
    /// The port the relay listens on.
    relay: u16,
    until: Timestamp,
}

/// Opens the bridge. There is no relay to go with it when the bridge keeps the one it had.
pub async fn open(order: Order) -> Result<(api::Opened, Option<Relay>), String> {
    let (path, listener) = {
        let (keeper, ports) = (order.keeper.clone(), order.ports);
        blocking(move || {
            let path = path(&keeper).map_err(|failure| failure.to_string())?;
            Ok::<_, String>((path, listen(path.here, ports)?))
        })
        .await??
    };
    let cannot = |error: io::Error| format!("the relay cannot listen: {error}");
    let port = listener.local_addr().map_err(cannot)?.port();
    listener.set_nonblocking(true).map_err(cannot)?;
    let listener = TcpListener::from_std(listener).map_err(cannot)?;

    let client = Client::new(format!("http://{}", path.keeper));
    let ask = api::Open {
        place: order.place.clone(),
        relay: port,
        name: order.name,
        seconds: order.seconds,
        password: order.password,
        host: order.host,
        only: order.only,
    };
    let answer = {
        let client = client.clone();
        blocking(move || client.open(&ask))
    };
    tokio::pin!(answer);
    // until the keeper says yes, whoever connects follows an older bridge that had this address
    let opened = loop {
        tokio::select! {
            biased;
            opened = &mut answer => break opened?,
            stale = listener.accept() => drop(stale),
        }
    };
    while listener.accept().now_or_never().is_some() {}

    let opened = opened.map_err(|failure| failure.to_string())?;
    let relay = (!opened.kept_relay).then(|| Relay {
        arrivals: Arrivals {
            listener,
            keeper: path.keeper.ip(),
        },
        lease: Lease {
            client,
            name: opened.bridge.name.clone(),
            relay: port,
            until: opened.bridge.until,
        },
        place: order.place,
    });
    Ok((opened, relay))
}

impl Relay {
    /// Carries connections until the bridge ends, and cuts the ones still open then.
    pub async fn hold(self) -> Ended {
        tokio::select! {
            ended = self.lease.ended() => ended,
            never = serve(self.arrivals, self.place) => match never {},
        }
    }
}

impl Lease {
    /// Asks the keeper every few seconds whether the bridge is still this relay's. A keeper that
    /// is away is asked until the lease it last gave is over; one that answers has the last word.
    async fn ended(&self) -> Ended {
        let relay = self.relay;
        let mut until = self.until;
        loop {
            // when this clock has the lease over, the keeper may have started it over, or have
            // another clock
            sleep(match left(until) {
                Duration::ZERO => LAST_CALL,
                left => left.min(BEAT),
            })
            .await;
            let (client, name) = (self.client.clone(), self.name.clone());
            let beat = blocking(move || client.beat(&name, relay));
            match timeout(left(until).max(LAST_CALL), beat).await {
                Ok(Ok(Ok(Some(renewed)))) => until = renewed,
                Ok(Ok(Ok(None))) if !left(until).is_zero() => return Ended::Closed,
                _ if left(until).is_zero() => return Ended::Over,
                _ => {}
            }
        }
    }
}

impl Listener for Arrivals {
    type Io = TcpStream;
    type Addr = SocketAddr;

    /// The next connection of the keeper's machine. Others are dropped.
    async fn accept(&mut self) -> (TcpStream, SocketAddr) {
        loop {
            match self.listener.accept().await {
                Ok((stream, peer)) if peer.ip().to_canonical() == self.keeper.to_canonical() => {
                    let _ = stream.set_nodelay(true);
                    return (stream, peer);
                }
                Ok(_) => {}
                // most likely out of file descriptors, which connections that end give back
                Err(_) => sleep(Duration::from_millis(100)).await,
            }
        }
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.listener.local_addr()
    }
}

/// Brings whoever arrives to `place`.
async fn serve(mut arrivals: Arrivals, place: Place) -> Infallible {
    match place {
        Place::Port(port) => {
            let mut crossings = JoinSet::new();
            loop {
                tokio::select! {
                    (stream, _) = arrivals.accept() => {
                        crossings.spawn(cross(stream, port));
                    }
                    Some(_) = crossings.join_next() => {}
                }
            }
        }
        Place::Files(files) => {
            // it has no end, and its result says nothing
            let _ = axum::serve(arrivals, files::router(files)).await;
            pending().await
        }
    }
}

/// Waits for the end of a bridge whose relay is another process.
pub async fn watch(client: &Client, name: &Name) -> Ended {
    loop {
        sleep(BEAT).await;
        let (client, wanted) = (client.clone(), name.clone());
        let bridges = blocking(move || client.bridges()).await;
        if let Ok(Ok(open)) = bridges
            && !open.bridges.iter().any(|bridge| bridge.name == wanted)
        {
            return Ended::Closed;
        }
    }
}

/// The time until `until`, by the wall clock, which goes on while a laptop sleeps.
fn left(until: Timestamp) -> Duration {
    Duration::try_from(until.duration_since(Timestamp::now())).unwrap_or_default()
}

/// Carries one connection to the service.
async fn cross(mut far: TcpStream, port: u16) {
    for ip in LOOPBACK {
        if let Ok(mut near) = TcpStream::connect((ip, port)).await {
            let _ = near.set_nodelay(true);
            let _ = copy_bidirectional(&mut far, &mut near).await;
            return;
        }
    }
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, String> {
    let done = tokio::task::spawn_blocking(work).await;
    done.map_err(|error| format!("the relay failed: {error}"))
}

/// What a detached relay tells the command that started it, as one line of JSON.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Outcome {
    Open(Box<api::Opened>),
    Failed(String),
}

/// Opens the bridge with a relay that outlives this process and its terminal.
pub fn detach(order: &Order) -> Result<api::Opened, String> {
    let cannot = |error: io::Error| format!("cannot start the relay: {error}");
    keep_from_children();
    let mut child = Command::new(std::env::current_exe().map_err(cannot)?)
        .arg(COMMAND)
        .arg(serde_json::to_string(order).expect("an order is plain data"))
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(cannot)?;
    let mut line = String::new();
    if let Some(stdout) = child.stdout.take() {
        BufReader::new(stdout)
            .read_line(&mut line)
            .map_err(cannot)?;
    }
    match serde_json::from_str(&line) {
        Ok(Outcome::Open(opened)) => Ok(*opened),
        Ok(Outcome::Failed(error)) => Err(error),
        Err(_) => Err("the relay ended before it could open the bridge. try again".to_owned()),
    }
}

/// Keeps every file this process was started with, past the standard three, from the relay.
/// Whoever waits for one of them to close would wait as long as the bridge is open.
fn keep_from_children() {
    let Ok(open) = std::fs::read_dir("/dev/fd") else {
        return;
    };
    let numbers: Vec<i32> = open
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
        .filter(|number| *number > 2)
        .collect();
    for number in numbers {
        // SAFETY: the borrow ends with the call, which changes a flag and nothing else. On a
        // number that is closed by now, such as the listing's own, it fails.
        let file = unsafe { std::os::fd::BorrowedFd::borrow_raw(number) };
        let _ = rustix::io::fcntl_setfd(file, rustix::io::FdFlags::CLOEXEC);
    }
}

/// Raises how many files this process may have open, as far as it may do so itself. Each visitor
/// takes two, and some systems start a process with no more than 256.
fn open_more_files() {
    const FILES: u64 = 10_240;
    let limit = getrlimit(Resource::Nofile);
    let more = limit.maximum.map_or(FILES, |most| most.min(FILES));
    if limit.current.is_some_and(|files| files < more) {
        let current = Some(more);
        let _ = setrlimit(Resource::Nofile, Rlimit { current, ..limit });
    }
}

/// Runs as the detached relay that [`detach`] starts, until the bridge ends.
pub fn run(order: &str) -> Result<(), String> {
    // a session of its own, so that neither the terminal nor its shell takes the relay with it
    let _ = rustix::process::setsid();
    open_more_files();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("the relay cannot run: {error}"))?;
    let result = runtime.block_on(async {
        let opened = match serde_json::from_str(order) {
            Ok(order) => open(order).await,
            Err(error) => Err(format!("the relay's order does not parse: {error}")),
        };
        let (opened, relay) = match opened {
            Ok(opened) => opened,
            Err(error) => {
                let _ = report(&Outcome::Failed(error.clone()));
                return Err(error);
            }
        };
        let told = report(&Outcome::Open(Box::new(opened)));
        let Some(relay) = relay else {
            return Ok(());
        };
        if told.is_err() {
            // nobody heard the address, so nobody knows that the port is public
            let Lease { client, name, .. } = relay.lease;
            drop(relay.arrivals);
            return match blocking(move || client.close(&name)).await? {
                Ok(()) => Ok(()),
                Err(failure) => Err(failure.to_string()),
            };
        }
        relay.hold().await;
        Ok(())
    });
    // a beat still on its way is of no more use
    runtime.shutdown_background();
    result
}

/// Tells the command that waits, and lets go of the pipe to it.
fn report(outcome: &Outcome) -> io::Result<()> {
    let mut line = serde_json::to_string(outcome)?;
    line.push('\n');
    let mut stdout = io::stdout();
    let told = stdout
        .write_all(line.as_bytes())
        .and_then(|()| stdout.flush());
    let null = std::fs::File::options().write(true).open("/dev/null")?;
    rustix::stdio::dup2_stdout(&null)?;
    told
}
