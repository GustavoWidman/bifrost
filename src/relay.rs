//! The near end of a bridge: takes the proxy's connections on this machine's tailnet address, and
//! carries them to a port of its loopback or answers them with files. It runs the service on that
//! port if it was told to, and lives as long as the bridge.

use std::convert::Infallible;
use std::future::pending;
use std::io::{self, BufRead, BufReader, Write};
use std::net::{
    IpAddr, SocketAddr, TcpListener as StdListener, TcpStream as StdStream, ToSocketAddrs,
};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Duration;

use axum::serve::Listener;
use futures_util::FutureExt;
use jiff::Timestamp;
use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
use serde::{Deserialize, Serialize};
use tokio::io::AsyncReadExt;
use tokio::io::copy_bidirectional;
use tokio::net::unix::pipe;
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;
use tokio::time::{Instant, sleep, timeout};

use crate::api;
use crate::client::{CONNECT, Client, Failure};
use crate::config::{KeeperUrl, Ports};
use crate::files;
use crate::ledger::{HostHeader, Place};
use crate::name::Name;
use crate::program::{Care, GOING, Program, Server, Slot};
use crate::random;
use crate::service::{self, LOOPBACK};

/// How often a relay asks whether its bridge is still open.
const BEAT: Duration = Duration::from_secs(5);

/// How often a service that comes or goes is looked at.
const LOOK: Duration = Duration::from_millis(200);

/// How often a relay with a program looks whether the service on its port is gone.
const TURN: Duration = Duration::from_secs(1);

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
    /// The `Host` a service gets, or nothing for one it answers to.
    pub host: Option<HostHeader>,
    pub only: Option<api::Only>,
    /// What runs the service, if the relay is to run it.
    pub program: Option<Program>,
}

/// What came of an order.
#[derive(Debug, Serialize, Deserialize)]
pub struct Opening {
    pub opened: api::Opened,
    /// The `Host` the service gets.
    pub host: HostHeader,
    pub service: Runs,
}

/// Who runs what a bridge leads to.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Runs {
    /// Nobody that bifrost knows of.
    Itself,
    /// This order's relay, which has its output go to a file.
    Here(PathBuf),
    /// The relay of an order before this one.
    Already,
}

/// What a relay does for the service on its port.
enum Turn {
    /// It runs it.
    Now(Box<Server>),
    /// Another relay runs it. This one has a program of its own for when that one stops.
    Next(Program),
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
    /// Nothing when the bridge keeps the relay it had.
    arrivals: Option<Arrivals>,
    lease: Lease,
    /// Nothing when the service is none of this relay's business.
    turn: Option<Turn>,
}

/// The connections that come over the bridge.
struct Arrivals {
    listener: TcpListener,
    /// The one machine they come from.
    keeper: IpAddr,
}

/// The time there is for a bridge.
struct Lease {
    /// Speaks to the keeper by the address the relay found it at, so that the keeper sees the
    /// same address of this machine each time.
    client: Client,
    name: Name,
    /// Where the bridge leads.
    place: Place,
    /// The port this relay listens on, if the bridge comes to it.
    relay: Option<u16>,
    until: Timestamp,
}

/// An order whose place is ready for visitors.
pub struct Prepared {
    order: Order,
    path: Path,
    client: Client,
    host: HostHeader,
    service: Runs,
    turn: Option<Turn>,
}

/// Sees to it that there is something at the place of `order`, and starts the service if it comes
/// with a program. When this is dropped before its end, the service is stopped.
pub async fn prepare(order: Order) -> Result<Prepared, String> {
    let keeper = order.keeper.clone();
    let path = blocking(move || path(&keeper)).await?;
    let path = path.map_err(|failure| failure.to_string())?;
    let mut prepared = Prepared {
        client: Client::new(format!("http://{}", path.keeper)),
        path,
        host: order.host.unwrap_or(HostHeader::Public),
        service: Runs::Itself,
        turn: None,
        order,
    };
    let Place::Port(port) = prepared.order.place else {
        return Ok(prepared);
    };
    let deadline = Instant::now() + GOING;
    loop {
        prepared.service = match runs(port, &prepared.client, deadline).await? {
            true => Runs::Already,
            false => Runs::Itself,
        };
        if prepared.service == Runs::Itself
            && let Some(program) = prepared.order.program.clone()
        {
            let Some(slot) = Slot::take(port)? else {
                // another relay was faster, and is waited for
                continue;
            };
            let server = Server::start(slot, program).await?;
            prepared.service = Runs::Here(server.log().to_owned());
            prepared.turn = Some(Turn::Now(Box::new(server)));
        }
        let asked = prepared.order.host;
        let host = blocking(move || {
            let service = service::find(port)?;
            Some(asked.unwrap_or_else(|| service::host_header(service)))
        });
        match host.await? {
            Some(host) => {
                prepared.host = host;
                break;
            }
            // it may be between two runs, or about to go with its relay
            None if prepared.service == Runs::Already && Instant::now() < deadline => {
                sleep(LOOK).await;
            }
            None => {
                let error = silence(port, &prepared.service)?;
                prepared.stop().await;
                return Err(error);
            }
        }
    }
    if prepared.service == Runs::Already {
        prepared.turn = prepared.order.program.take().map(Turn::Next);
    }
    Ok(prepared)
}

/// Why there is nothing to open on `port`.
fn silence(port: u16, service: &Runs) -> Result<String, String> {
    Ok(match service {
        Runs::Already => format!(
            "the service that bifrost runs on port {port} doesn't answer right now. its output is \
             in {}",
            Slot::log_of(port)?.display()
        ),
        _ => format!(
            "nothing answers on port {port} of this machine. start the service, then open it again"
        ),
    })
}

/// Whether a relay runs the service on `port`, which it does as long as any bridge leads there.
/// Waits until `deadline` for one that comes or goes.
async fn runs(port: u16, client: &Client, deadline: Instant) -> Result<bool, String> {
    while !Slot::is_free(port) {
        let client = client.clone();
        let open = blocking(move || client.until(&Place::Port(port), None)).await?;
        if open.map_err(|failure| failure.to_string())?.is_some() {
            return Ok(true);
        }
        if Instant::now() > deadline {
            return Err(format!(
                "bifrost starts or stops a service on port {port} right now. try again in a moment"
            ));
        }
        sleep(LOOK).await;
    }
    Ok(false)
}

impl Prepared {
    /// Opens the bridge. A bridge that keeps the relay it had doesn't lead to this one.
    pub async fn open(self) -> Result<(Opening, Relay), String> {
        let (order, path, client) = (&self.order, self.path, self.client.clone());
        let ports = order.ports;
        let listener = match blocking(move || listen(path.here, ports)).await? {
            Ok(listener) => listener,
            Err(error) => {
                self.stop().await;
                return Err(error);
            }
        };
        match ask(order, self.host, client.clone(), listener).await {
            Ok((opened, listener, port)) => {
                let arrivals = (!opened.kept_relay).then(|| Arrivals {
                    listener,
                    keeper: path.keeper.ip(),
                });
                let turn = match self.turn {
                    // the bridge was open all along, and so the service goes on
                    Some(Turn::Next(_)) if opened.kept_relay => None,
                    turn => turn,
                };
                let relay = Relay {
                    lease: Lease {
                        client,
                        name: opened.bridge.name.clone(),
                        place: self.order.place,
                        relay: arrivals.is_some().then_some(port),
                        until: opened.bridge.until,
                    },
                    arrivals,
                    turn,
                };
                let opening = Opening {
                    opened,
                    host: self.host,
                    service: self.service,
                };
                Ok((opening, relay))
            }
            Err(error) => {
                self.stop().await;
                Err(error)
            }
        }
    }

    async fn stop(self) {
        if let Some(Turn::Now(server)) = self.turn {
            server.stop().await;
        }
    }
}

impl Turn {
    /// Runs the service, once it is this relay's turn. Never returns, and is safe to drop at any
    /// await point.
    async fn keep(&mut self, lease: &Lease) -> Infallible {
        loop {
            match self {
                Self::Now(server) => match server.keep().await {},
                Self::Next(program) => {
                    sleep(TURN).await;
                    if let Some(server) = lease.take_over(program).await {
                        *self = Self::Now(Box::new(server));
                    }
                }
            }
        }
    }
}

/// Has the keeper lead the bridge of `order` to `listener`, and returns that with its port.
async fn ask(
    order: &Order,
    host: HostHeader,
    client: Client,
    listener: StdListener,
) -> Result<(api::Opened, TcpListener, u16), String> {
    let cannot = |error: io::Error| format!("the relay cannot listen: {error}");
    let port = listener.local_addr().map_err(cannot)?.port();
    listener.set_nonblocking(true).map_err(cannot)?;
    let listener = TcpListener::from_std(listener).map_err(cannot)?;
    let ask = api::Open {
        place: order.place.clone(),
        relay: port,
        name: order.name.clone(),
        seconds: order.seconds,
        password: order.password,
        host,
        only: order.only.clone(),
    };
    let answer = blocking(move || client.open(&ask));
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
    Ok((opened, listener, port))
}

impl Relay {
    /// Whether the bridge has any use for this one.
    fn is_needed(&self) -> bool {
        self.arrivals.is_some() || self.turn.is_some()
    }

    /// Carries connections until the bridge ends or `stop` does, and says how the bridge ended.
    /// Connections that are open then are cut. A service that this relay runs goes on until no
    /// other bridge leads to it.
    pub async fn hold(self, stop: impl Future<Output = ()>) -> Option<Ended> {
        let Self {
            arrivals,
            lease,
            mut turn,
        } = self;
        tokio::pin!(stop);
        let service = async {
            match &mut turn {
                Some(turn) => turn.keep(&lease).await,
                None => pending().await,
            }
        };
        let crossings = async {
            match arrivals {
                Some(arrivals) => serve(arrivals, lease.place.clone()).await,
                None => pending().await,
            }
        };
        let ended = tokio::select! {
            ended = lease.ended() => Some(ended),
            () = &mut stop => None,
            never = service => match never {},
            never = crossings => match never {},
        };
        if let Some(Turn::Now(server)) = &mut turn
            && ended.is_some()
        {
            tokio::select! {
                () = lease.unused() => {}
                () = stop => {}
                never = server.keep() => match never {},
            }
        }
        if let Some(Turn::Now(server)) = turn {
            server.stop().await;
        }
        ended
    }
}

impl Relay {
    /// Closes the bridge again, unless it was there before.
    async fn abandon(self) -> Result<(), String> {
        let Lease { client, name, .. } = self.lease;
        let closed = match self.arrivals.is_some() {
            true => blocking(move || client.close(&name)).await?,
            false => Ok(()),
        };
        if let Some(Turn::Now(server)) = self.turn {
            server.stop().await;
        }
        closed.map_err(|failure| failure.to_string())
    }
}

impl Lease {
    /// Asks the keeper every few seconds whether the bridge is still this relay's. A keeper that
    /// is away is asked until the lease it last gave is over; one that answers has the last word.
    async fn ended(&self) -> Ended {
        let mut until = self.until;
        loop {
            // when this clock has the lease over, the keeper may have started it over, or have
            // another clock
            sleep(match left(until) {
                Duration::ZERO => LAST_CALL,
                left => left.min(BEAT),
            })
            .await;
            let (client, name, place) =
                (self.client.clone(), self.name.clone(), self.place.clone());
            let relay = self.relay;
            let beat = blocking(move || match relay {
                Some(relay) => client.beat(&name, relay),
                None => client.until(&place, Some(&name)),
            });
            match timeout(left(until).max(LAST_CALL), beat).await {
                Ok(Ok(Ok(Some(renewed)))) => until = renewed,
                Ok(Ok(Ok(None))) if !left(until).is_zero() => return Ended::Closed,
                _ if left(until).is_zero() => return Ended::Over,
                _ => {}
            }
        }
    }

    /// Waits until no bridge leads to the place any longer. A keeper that is away is asked until
    /// the last lease it told of is over.
    async fn unused(&self) {
        let mut until = Timestamp::now();
        loop {
            let (client, place) = (self.client.clone(), self.place.clone());
            match blocking(move || client.until(&place, None)).await {
                Ok(Ok(Some(renewed))) => until = renewed,
                Ok(Ok(None)) => return,
                _ if left(until).is_zero() => return,
                _ => {}
            }
            sleep(left(until).clamp(LAST_CALL, BEAT)).await;
        }
    }

    /// The service with `program`, if nobody runs one on the port by now and the bridge is open.
    async fn take_over(&self, program: &Program) -> Option<Server> {
        let Place::Port(port) = self.place else {
            return None;
        };
        if !Slot::is_free(port) {
            return None;
        }
        // whoever closed the bridge was told that the port is free, before this relay hears of it
        let (client, name, place) = (self.client.clone(), self.name.clone(), self.place.clone());
        let open = blocking(move || client.until(&place, Some(&name))).await;
        if matches!(open, Ok(Ok(None))) {
            return None;
        }
        let slot = Slot::take(port).ok().flatten()?;
        let care = Care::new().ok()?;
        Server::idle(slot, program.clone(), care).await.ok()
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
    Open(Box<Opening>),
    Failed(String),
}

/// Opens the bridge with a relay that outlives this process and its terminal.
pub fn detach(order: &Order) -> Result<Opening, String> {
    let cannot = |error: io::Error| format!("cannot start the relay: {error}");
    keep_from_children();
    let mut child = Command::new(std::env::current_exe().map_err(cannot)?)
        .arg(COMMAND)
        .arg(order.keeper.to_string())
        .current_dir("/")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(cannot)?;
    // not on the command line, where whoever looks for the program to end it would find the relay
    let mut told = serde_json::to_string(order).expect("an order is plain data");
    told.push('\n');
    // stays open until this process ends, as the relay gives up on an order nobody waits for
    let mut stdin = child.stdin.take();
    if let Some(stdin) = &mut stdin {
        // a relay that ended already is noticed below
        let _ = stdin.write_all(told.as_bytes());
    }
    let mut line = String::new();
    if let Some(stdout) = child.stdout.take() {
        BufReader::new(stdout)
            .read_line(&mut line)
            .map_err(cannot)?;
    }
    match serde_json::from_str(&line) {
        Ok(Outcome::Open(opening)) => Ok(*opening),
        Ok(Outcome::Failed(error)) => Err(error),
        Err(_) => Err("the relay ended before it could open the bridge. try again".to_owned()),
    }
}

/// Keeps every file this process was started with, past the standard three, from the relay.
/// Whoever waits for one of them to close would wait as long as the bridge is open.
pub fn keep_from_children() {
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
pub fn run() -> Result<(), String> {
    // a session of its own, so that neither the terminal nor its shell takes the relay with it
    let _ = rustix::process::setsid();
    open_more_files();
    let mut order = String::new();
    io::stdin()
        .read_line(&mut order)
        .map_err(|error| format!("the relay cannot read its order: {error}"))?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("the relay cannot run: {error}"))?;
    let result = runtime.block_on(async {
        let order = serde_json::from_str(&order)
            .map_err(|error| format!("the relay's order does not parse: {error}"));
        let prepared = tokio::select! {
            prepared = async { prepare(order?).await } => prepared,
            () = abandoned() => return Ok(()),
        };
        // the keeper's answer is waited for in any case, as there may be a bridge to close
        let opened = match prepared {
            Ok(prepared) => prepared.open().await,
            Err(error) => Err(error),
        };
        let (opening, relay) = match opened {
            Ok(opened) => opened,
            Err(error) => {
                let _ = report(&Outcome::Failed(error.clone()));
                return Err(error);
            }
        };
        if report(&Outcome::Open(Box::new(opening))).is_err() {
            // nobody heard the address, so nobody knows that the place is public
            return relay.abandon().await;
        }
        if relay.is_needed() {
            relay.hold(pending()).await;
        }
        Ok(())
    });
    // a beat still on its way is of no more use
    runtime.shutdown_background();
    result
}

/// Waits until the command that started this process has ended, which closes the pipe on stdin.
async fn abandoned() {
    let stdin = rustix::stdio::stdin().try_clone_to_owned();
    match stdin.and_then(pipe::Receiver::from_owned_fd) {
        Ok(mut stdin) => {
            let _ = stdin.read(&mut [0]).await;
        }
        Err(_) => pending().await,
    }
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
