//! The keeper as a process: its api on the tailnet, and the proxy beside it.

use std::collections::VecDeque;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::{ConnectInfo, FromRequest, FromRequestParts, Path, Request, State};
use axum::http::request::Parts;
use axum::http::{StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use jiff::Timestamp;
use serde::de::DeserializeOwned;
use tokio::net::TcpListener;
use tokio::signal::unix::{SignalKind, signal};
use tokio::time::sleep;

use crate::api;
use crate::config::Ports;
use crate::door;
use crate::keeper::{self, Fault, Keeper, Settings};
use crate::ledger::{Ask, Limit, NEVER, Place, Refused};
use crate::name::{Name, Zones};
use crate::password;
use crate::proxy::Upstreamer;
use crate::range::Range;
use crate::rule::Rule;
use crate::whois::{Denied, Gate};

/// How often a reader of the access log looks for new lines.
const LOG_PACE: Duration = Duration::from_millis(250);
/// The most of the access log that is read at once.
const LOG_CHUNK: u64 = 256 << 10;

/// How long a keeper that has to end leaves for the answer to the change that found out.
const LAST_WORDS: Duration = Duration::from_millis(200);

/// What `bifrost serve` is told.
#[derive(Debug)]
pub struct Options {
    pub zones: Zones,
    pub listen: SocketAddr,
    pub proxy: SocketAddr,
    pub limit: Limit,
    pub state: PathBuf,
    pub runtime: PathBuf,
    pub upstreamer: PathBuf,
    pub gate: Gate,
}

/// Serves until SIGTERM or SIGINT. It ends with an error when the proxy does or takes no more
/// changes, and leaves no proxy behind.
pub async fn serve(options: Options) -> Result<(), String> {
    let on_signal = |kind| signal(kind).map_err(|error| format!("cannot take signals: {error}"));
    let mut terminate = on_signal(SignalKind::terminate())?;
    let mut interrupt = on_signal(SignalKind::interrupt())?;
    let stopped = async {
        tokio::select! {
            _ = terminate.recv() => {}
            _ = interrupt.recv() => {}
        }
    };
    tokio::pin!(stopped);

    for directory in [&options.state, &options.runtime] {
        std::fs::create_dir_all(directory)
            .map_err(|error| format!("cannot make {}: {error}", directory.display()))?;
    }
    // before the state is read, as a second keeper stops here
    let listener = TcpListener::bind(options.listen)
        .await
        .map_err(|error| format!("cannot listen on {}: {error}", options.listen))?;
    // no port of its own to configure: the proxy is told which one it got
    let door = async {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let at = listener.local_addr()?;
        Ok::<_, std::io::Error>((listener, at))
    };
    let (door, door_at) = door
        .await
        .map_err(|error| format!("cannot listen for the proxy's questions: {error}"))?;
    let upstreamer = Upstreamer {
        program: options.upstreamer,
        listen: options.proxy,
        config: options.runtime.join("upstreamer.json"),
        socket: options.runtime.join("reload"),
    };
    let keeper = Arc::new(Keeper::load(Settings {
        zones: options.zones,
        limit: options.limit,
        ledger: options.state.join("bridges.json"),
        access_log: options.runtime.join("access.log"),
        door: door_at,
        upstreamer: upstreamer.clone(),
    })?);

    let mut proxy = tokio::select! {
        started = upstreamer.start() => started?,
        () = &mut stopped => return Ok(()),
    };
    eprintln!(
        "bifrost: keeping the bridges of {} on {}, proxy on {}",
        keeper.settings.zones.public.as_str(),
        options.listen,
        options.proxy
    );
    tokio::spawn(Arc::clone(&keeper).tend());
    tokio::spawn(Arc::clone(&keeper).trim());
    let app = App {
        keeper: Arc::clone(&keeper),
        gate: Arc::new(options.gate),
    };
    let service = router(app).into_make_service_with_connect_info::<SocketAddr>();
    let done = tokio::select! {
        served = async { axum::serve(listener, service).await } => {
            Err(format!("the api stopped: {served:?}"))
        }
        served = async { axum::serve(door, door::router(Arc::clone(&keeper))).await } => {
            Err(format!("the door stopped: {served:?}"))
        }
        ended = proxy.ended() => Err(match ended {
            Ok(status) => format!("the proxy stopped: {status}"),
            Err(error) => format!("the proxy is lost: {error}"),
        }),
        () = async {
            keeper.lost().await;
            sleep(LAST_WORDS).await;
        } => Err("the proxy takes no more changes".to_owned()),
        () = &mut stopped => Ok(()),
    };
    eprintln!("bifrost: stopping");
    proxy.stop().await;
    done
}

#[derive(Clone)]
struct App {
    keeper: Arc<Keeper>,
    gate: Arc<Gate>,
}

fn router(app: App) -> Router {
    Router::new()
        .route("/healthz", get(async || "ok"))
        .route("/api/about", get(about))
        .route("/api/bridges", get(list).post(open))
        .route("/api/bridges/{name}", delete(close))
        .route("/api/bridges/{name}/beat", post(beat))
        .route("/api/bridges/{name}/extend", post(extend))
        .route("/api/bridges/{name}/logs", get(logs))
        .route("/api/dial", post(dial))
        .fallback(async || Refusal::new(StatusCode::NOT_FOUND, "the keeper has nothing there"))
        .method_not_allowed_fallback(async || {
            let status = StatusCode::METHOD_NOT_ALLOWED;
            Refusal::new(status, "the keeper doesn't do that there")
        })
        .layer(middleware::from_fn(no_rebinding))
        .with_state(app)
}

/// An answer that says why not.
#[derive(Debug)]
struct Refusal {
    status: StatusCode,
    error: String,
}

impl Refusal {
    fn new(status: StatusCode, error: impl Into<String>) -> Self {
        Self {
            status,
            error: error.into(),
        }
    }
}

impl IntoResponse for Refusal {
    fn into_response(self) -> Response {
        (self.status, Json(api::Refusal { error: self.error })).into_response()
    }
}

/// Refuses a request made to a public name. A page anyone made can point a name of its own at the
/// keeper's address, and the browser of a machine that is let in would then ask for it.
async fn no_rebinding(request: Request, next: Next) -> Response {
    let mut hosts = request.headers().get_all(header::HOST).iter();
    let host = hosts.next().and_then(|host| host.to_str().ok());
    match host.is_some_and(private) && hosts.next().is_none() {
        true => next.run(request).await,
        false => Refusal::new(
            StatusCode::FORBIDDEN,
            "the keeper answers to its ip address and its full name under ts.net only",
        )
        .into_response(),
    }
}

/// Whether `host`, as a request has it, is one nobody can point elsewhere: an ip address or a name
/// of the tailnet. A single label is not, as the network a machine is in chooses the domain it is
/// looked up under.
fn private(host: &str) -> bool {
    if host.parse::<SocketAddr>().is_ok() || host.parse::<IpAddr>().is_ok() {
        return true;
    }
    if let Some(v6) = host
        .strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
    {
        return v6.parse::<IpAddr>().is_ok();
    }
    let name = match host.rsplit_once(':') {
        Some((name, port)) if port.parse::<u16>().is_ok() => name,
        Some(_) => return false,
        None => host,
    };
    let name = name.strip_suffix('.').unwrap_or(name).to_ascii_lowercase();
    let label = |label: &str| {
        !label.is_empty()
            && label
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    };
    name.strip_suffix(".ts.net")
        .is_some_and(|rest| rest.split('.').all(label))
}

/// A machine of the tailnet that is let in.
struct Caller {
    node: String,
    ip: IpAddr,
    /// Where its network is on the internet.
    lan: Vec<Range>,
}

impl Caller {
    /// Its relay on `port`. A machine speaks for its own address alone.
    fn relay(&self, port: u16) -> Result<SocketAddr, Refusal> {
        match port {
            0 => Err(Refusal::new(
                StatusCode::BAD_REQUEST,
                "a relay can't listen on port 0",
            )),
            port => Ok(SocketAddr::new(self.ip, port)),
        }
    }
}

impl FromRequestParts<App> for Caller {
    type Rejection = Refusal;

    async fn from_request_parts(parts: &mut Parts, app: &App) -> Result<Self, Refusal> {
        let peer = ConnectInfo::<SocketAddr>::from_request_parts(parts, app)
            .await
            .map_err(|error| Refusal::new(StatusCode::INTERNAL_SERVER_ERROR, error.body_text()))?;
        let ip = peer.0.ip().to_canonical();
        let refuse = |error: String| Refusal::new(StatusCode::FORBIDDEN, error);
        match app.gate.admit(ip).await {
            Ok(node) => Ok(Self {
                node: node.name,
                ip,
                lan: node.lan,
            }),
            Err(Denied::Stranger) => Err(refuse(format!(
                "the keeper doesn't let {ip} in: tailscale knows no machine there"
            ))),
            Err(Denied::NotAllowed(node)) => Err(refuse(format!(
                "the keeper doesn't let {node} in. add one of its tags or its user to the \
                 keeper's --allow"
            ))),
            Err(Denied::Unsure(error)) => {
                eprintln!("bifrost: cannot ask tailscaled who {ip} is: {error}");
                Err(Refusal::new(
                    StatusCode::SERVICE_UNAVAILABLE,
                    format!("the keeper can't ask its tailscaled who you are: {error}"),
                ))
            }
        }
    }
}

/// A JSON body, which no other site's page can send without asking first.
struct Order<T>(T);

impl<T: DeserializeOwned> FromRequest<App> for Order<T> {
    type Rejection = Refusal;

    async fn from_request(request: Request, app: &App) -> Result<Self, Refusal> {
        match Json::<T>::from_request(request, app).await {
            Ok(Json(order)) => Ok(Self(order)),
            Err(error) => Err(Refusal::new(error.status(), error.body_text())),
        }
    }
}

fn named(name: &str) -> Result<Name, Refusal> {
    name.parse()
        .map_err(|error: String| Refusal::new(StatusCode::BAD_REQUEST, error))
}

impl Caller {
    fn refused(&self, fault: Fault) -> Refusal {
        let status = match &fault {
            Fault::Refused(Refused::Taken { .. }) => StatusCode::CONFLICT,
            Fault::Refused(Refused::Unknown(_)) => StatusCode::NOT_FOUND,
            Fault::Refused(Refused::TooLong { .. } | Refused::NoTime) => StatusCode::BAD_REQUEST,
            Fault::Unreachable(relay) => return self.unreachable(*relay),
            Fault::Broken(error) => {
                eprintln!("bifrost: {error}");
                StatusCode::INTERNAL_SERVER_ERROR
            }
        };
        Refusal::new(status, fault.to_string())
    }

    /// The rule that `only` asks for, about this machine's own network.
    fn rule(&self, only: api::Only, zones: &Zones) -> Result<Rule, Refusal> {
        let refuse = |error: String| Err(Refusal::new(StatusCode::BAD_REQUEST, error));
        if only.tailnet && zones.tailnet.is_none() {
            return refuse(
                "this keeper has no tailnet zone, so tailnet devices would reach it as \
                 strangers. set --tailnet-zone on the keeper"
                    .to_owned(),
            );
        }
        if only.lan && self.lan.is_empty() {
            return refuse(format!(
                "tailscale doesn't know the public address of {}'s network, so bifrost can't \
                 tell who is on its lan. name the range with --only",
                self.node
            ));
        }
        let lan = match only.lan {
            true => self.lan.clone(),
            false => Vec::new(),
        };
        Rule::new(only.tailnet, only.ranges, lan).or_else(|error| refuse(error.to_owned()))
    }

    fn unreachable(&self, relay: SocketAddr) -> Refusal {
        let node = &self.node;
        let port = relay.port();
        let ports = Ports::default();
        let open = match ports.contains(port) {
            true => ports.to_string(),
            false => port.to_string(),
        };
        Refusal::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!(
                "the keeper can't reach {node} on tcp {port}, where the relay listens. open tcp \
                 {open} on {node}'s tailnet interface"
            ),
        )
    }
}

/// What the log says a bridge is open until.
fn end(until: Timestamp) -> String {
    match until == NEVER {
        true => "it is closed".to_owned(),
        false => until.to_string(),
    }
}

async fn about(State(app): State<App>, caller: Caller) -> Json<api::About> {
    let settings = &app.keeper.settings;
    Json(api::About {
        version: env!("CARGO_PKG_VERSION").to_owned(),
        zone: settings.zones.public.as_str().to_owned(),
        tailnet_zone: settings
            .zones
            .tailnet
            .as_ref()
            .map(|zone| zone.as_str().to_owned()),
        node: caller.node,
        max_seconds: settings.limit.0,
    })
}

async fn open(
    State(app): State<App>,
    caller: Caller,
    Order(order): Order<api::Open>,
) -> Result<Json<api::Opened>, Refusal> {
    let limit = app.keeper.settings.limit;
    let term = limit.term(order.seconds);
    let term = term.map_err(|refused| caller.refused(refused.into()))?;
    if order.place == Place::Port(0) {
        let error = "a service can't listen on port 0";
        return Err(Refusal::new(StatusCode::BAD_REQUEST, error));
    }
    let zones = &app.keeper.settings.zones;
    if let Some(name) = order.name.as_ref().filter(|name| zones.hide(name)) {
        let error = format!(
            "{name} can't be a bridge's name here: the tailnet zone is there. pick another name"
        );
        return Err(Refusal::new(StatusCode::BAD_REQUEST, error));
    }
    let only = order
        .only
        .map(|only| caller.rule(only, zones))
        .transpose()?;
    let minted = match order.password {
        true => Some(password::mint().map_err(|error| caller.refused(Fault::Broken(error)))?),
        false => None,
    };
    let (password, hash) = minted.unzip();
    let ask = Ask {
        node: caller.node.clone(),
        place: order.place,
        relay: caller.relay(order.relay)?,
        name: order.name,
        term,
        password: hash,
        host: order.host,
        only,
    };
    let opened = app.keeper.open(ask).await;
    let (bridge, kept_relay) = opened.map_err(|fault| caller.refused(fault))?;
    eprintln!(
        "bifrost: {} opened {} to its {} until {}",
        caller.node,
        bridge.name,
        bridge.place,
        end(bridge.until)
    );
    Ok(Json(api::Opened {
        bridge,
        password,
        kept_relay,
    }))
}

async fn list(State(app): State<App>, caller: Caller) -> Json<api::Bridges> {
    Json(api::Bridges {
        node: caller.node,
        bridges: app.keeper.bridges().await,
    })
}

async fn beat(
    State(app): State<App>,
    caller: Caller,
    Path(name): Path<String>,
    Order(relay): Order<api::Relay>,
) -> Result<Json<api::Lease>, Refusal> {
    let name = named(&name)?;
    let relay = caller.relay(relay.relay)?;
    let until = app
        .keeper
        .beat(name.clone(), relay, caller.lan.clone())
        .await;
    match until.map_err(|fault| caller.refused(fault))? {
        Some(until) => Ok(Json(api::Lease { until })),
        None => Err(Refusal::new(
            StatusCode::GONE,
            format!("{name} is not this relay's bridge anymore"),
        )),
    }
}

async fn extend(
    State(app): State<App>,
    caller: Caller,
    Path(name): Path<String>,
    Order(order): Order<api::Extend>,
) -> Result<Json<api::Extended>, Refusal> {
    let name = named(&name)?;
    let term = app.keeper.settings.limit.term(order.seconds);
    let term = term.map_err(|refused| caller.refused(refused.into()))?;
    let bridge = app.keeper.extend(name, term).await;
    let bridge = bridge.map_err(|fault| caller.refused(fault))?;
    eprintln!(
        "bifrost: {} extended {} until {}",
        caller.node,
        bridge.name,
        end(bridge.until)
    );
    Ok(Json(api::Extended { bridge }))
}

async fn close(
    State(app): State<App>,
    caller: Caller,
    Path(name): Path<String>,
) -> Result<StatusCode, Refusal> {
    let name = named(&name)?;
    let closed = app.keeper.close(name.clone()).await;
    closed.map_err(|fault| caller.refused(fault))?;
    eprintln!("bifrost: {} closed {name}", caller.node);
    Ok(StatusCode::NO_CONTENT)
}

async fn dial(caller: Caller, Order(relay): Order<api::Relay>) -> Result<StatusCode, Refusal> {
    let relay = caller.relay(relay.relay)?;
    match keeper::reaches(relay).await {
        true => Ok(StatusCode::NO_CONTENT),
        false => Err(caller.unreachable(relay)),
    }
}

/// The lines of the access log about the bridge's name, as they come, until it closes. The ones
/// who may not cross it are among them, and links with a password in them are not.
async fn logs(
    State(app): State<App>,
    caller: Caller,
    Path(name): Path<String>,
) -> Result<Response, Refusal> {
    let name = named(&name)?;
    if !app.keeper.holds(&name).await {
        return Err(caller.refused(Refused::Unknown(name).into()));
    }
    let hosts = app.keeper.settings.zones.hosts(name.as_str());
    let tail = Tail::at_end(app.keeper.settings.access_log.clone());
    let lines = futures_util::stream::unfold(
        (app.keeper, name, hosts, tail),
        async |(keeper, name, hosts, mut tail)| {
            loop {
                if let Some(line) = tail.next(&hosts) {
                    return Some((Ok::<_, std::io::Error>(line), (keeper, name, hosts, tail)));
                }
                if !keeper.holds(&name).await {
                    return None;
                }
                sleep(LOG_PACE).await;
            }
        },
    );
    let headers = [(header::CONTENT_TYPE, "application/x-ndjson")];
    Ok((headers, Body::from_stream(lines)).into_response())
}

/// A reader at the end of a log that grows, and that starts anew when it is emptied.
struct Tail {
    path: PathBuf,
    position: u64,
    /// The start of a line whose end is not written yet.
    partial: Vec<u8>,
    ready: VecDeque<Vec<u8>>,
}

impl Tail {
    fn at_end(path: PathBuf) -> Self {
        let position = std::fs::metadata(&path).map_or(0, |log| log.len());
        Self {
            path,
            position,
            partial: Vec::new(),
            ready: VecDeque::new(),
        }
    }

    /// The next line about one of `hosts`, if it is there already.
    fn next(&mut self, hosts: &[String]) -> Option<Vec<u8>> {
        loop {
            while let Some(line) = self.ready.pop_front() {
                let crossing = serde_json::from_slice::<api::Crossing>(&line);
                let link = format!("{}/", door::PATH);
                if crossing.is_ok_and(|crossing| {
                    hosts.contains(&crossing.host) && !crossing.target.starts_with(&link)
                }) {
                    return Some(line);
                }
            }
            match self.read() {
                Ok(0) | Err(_) => return None,
                Ok(_) => {}
            }
        }
    }

    fn read(&mut self) -> std::io::Result<usize> {
        let mut log = File::open(&self.path)?;
        if log.metadata()?.len() < self.position {
            self.position = 0;
            self.partial.clear();
        }
        log.seek(SeekFrom::Start(self.position))?;
        let mut bytes = Vec::new();
        let read = log.take(LOG_CHUNK).read_to_end(&mut bytes)?;
        self.position += read as u64;
        for piece in bytes.split_inclusive(|byte| *byte == b'\n') {
            self.partial.extend_from_slice(piece);
            if piece.ends_with(b"\n") {
                self.ready.push_back(std::mem::take(&mut self.partial));
            }
        }
        Ok(read)
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    #[test]
    fn a_host_nobody_can_point_elsewhere_is_private() {
        for host in [
            "100.64.0.1:45733",
            "100.64.0.1",
            "[fd7a:115c:a1e0::1]:45733",
            "[::1]",
            "oracle.tail0000.ts.net",
            "Oracle.Tail0000.TS.net.:45733",
        ] {
            assert!(private(host), "{host}");
        }
    }

    #[test]
    fn a_public_name_is_not() {
        for host in [
            "",
            "evil",
            "evil:45733",
            "evil.example.com",
            "evil.example.com:45733",
            "ts.net.example.com",
            "evilts.net",
            ".ts.net",
            "100.64.0.1.example.com",
            "a:b:c",
            "oracle.tail0000.ts.net:port",
        ] {
            assert!(!private(host), "{host}");
        }
    }

    fn line(host: &str, target: &str) -> String {
        format!(
            r#"{{"ts":"2026-12-26T23:41:07.123Z","remote_ip":"203.0.113.9","host":"{host}","method":"GET","target":"{target}","status":200,"duration":0.012}}"#
        ) + "\n"
    }

    #[test]
    fn a_tail_has_the_hosts_lines_from_now_on_and_survives_an_emptied_log() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("access.log");
        let mut log = File::options()
            .create(true)
            .append(true)
            .open(&path)
            .unwrap();
        log.write_all((line("a", "/before") + &line("a", "/more")).as_bytes())
            .unwrap();
        let a = ["a".to_owned()];
        let mut tail = Tail::at_end(path);
        assert_eq!(tail.next(&a), None);

        let lines = line("b", "/other") + &line("a", "/split");
        let (start, end) = lines.split_at(200);
        log.write_all(start.as_bytes()).unwrap();
        assert_eq!(tail.next(&a), None);
        log.write_all(end.as_bytes()).unwrap();
        assert_eq!(tail.next(&a), Some(line("a", "/split").into_bytes()));

        log.set_len(0).unwrap();
        log.write_all(line("a", "/again").as_bytes()).unwrap();
        assert_eq!(tail.next(&a), Some(line("a", "/again").into_bytes()));
        log.write_all(line("a", "/.bifrost/k7Hq-wP2m-xR9d").as_bytes())
            .unwrap();
        assert_eq!(tail.next(&a), None);
    }
}
