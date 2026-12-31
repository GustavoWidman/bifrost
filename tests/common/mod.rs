//! A keeper with a real upstreamer, on loopback, and services to open bridges to.

pub mod tailscaled;

use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU16, Ordering};
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal, kill_process};
use serde_json::Value;
use tailscaled::Tailscaled;
use tempfile::TempDir;

pub const ZONE: &str = "preview.invalid";
pub const TAILNET_ZONE: &str = "tail.preview.invalid";

/// Ports a keeper takes: its api, its proxy and its relays.
const BLOCK: u16 = 32;
/// The blocks are below the ports systems hand out to connections, which a closed listener could
/// lose its port to.
const FIRST: u16 = 20_000;
const BLOCKS: u16 = 370;

/// The first port of a block, which is this test's as long as the lock on its file is held. Other
/// tests may run beside this one, in this process and in others.
///
/// Nothing listens on a port to find out whether it is free: a process that another test starts at
/// that moment has a copy of the listener, and answers there until it runs its own program.
pub fn block() -> (u16, File) {
    static NEXT: AtomicU16 = AtomicU16::new(0);
    let locks = std::env::temp_dir().join("bifrost-test-ports");
    std::fs::create_dir_all(&locks).unwrap();
    let offset = (std::process::id() % u32::from(BLOCKS)) as u16;
    loop {
        let index = (offset + NEXT.fetch_add(1, Ordering::Relaxed)) % BLOCKS;
        let first = FIRST + index * BLOCK;
        let lock = File::create(locks.join(first.to_string())).unwrap();
        if lock.try_lock().is_ok()
            && (first..first + BLOCK).all(|port| TcpStream::connect(("127.0.0.1", port)).is_err())
        {
            return (first, lock);
        }
    }
}

/// The upstreamer to test with.
pub fn upstreamer() -> PathBuf {
    if let Some(path) = std::env::var_os("BIFROST_TEST_UPSTREAMER") {
        return path.into();
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .map(|directory| directory.join("upstreamer"))
        .find(|program| program.is_file())
        .expect("these tests run a real upstreamer: put it on PATH or in BIFROST_TEST_UPSTREAMER")
}

pub struct World {
    pub tailscaled: Tailscaled,
    pub api: SocketAddr,
    pub proxy: SocketAddr,
    pub upstreamer: PathBuf,
    /// More arguments for the keeper.
    pub more: Vec<String>,
    keeper: Option<Child>,
    dir: TempDir,
    _ports: File,
}

impl World {
    pub fn start() -> Self {
        Self::with(&[], upstreamer())
    }

    /// A keeper with a zone for the tailnet too.
    pub fn with_tailnet_zone() -> Self {
        Self::with(&["--tailnet-zone", TAILNET_ZONE], upstreamer())
    }

    pub fn with(more: &[&str], upstreamer: PathBuf) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let (first, ports) = block();
        let mut world = Self {
            tailscaled: Tailscaled::start(&dir.path().join("tailscaled")),
            api: SocketAddr::from(([127, 0, 0, 1], first)),
            proxy: SocketAddr::from(([127, 0, 0, 1], first + 1)),
            upstreamer,
            more: more.iter().map(|text| (*text).to_owned()).collect(),
            keeper: None,
            dir,
            _ports: ports,
        };
        world.relay_ports(first + 2, first + BLOCK - 1);
        world.start_keeper();
        world
    }

    /// Has relays listen on `first` to `last` from now on.
    pub fn relay_ports(&self, first: u16, last: u16) {
        let config = format!(
            "url = \"http://{}\"\nrelay-ports = \"{first}-{last}\"\n",
            self.api
        );
        std::fs::create_dir_all(self.path("config/bifrost")).unwrap();
        std::fs::write(self.path("config/bifrost/config.toml"), config).unwrap();
    }

    /// Leaves the relays a single port, which each new one takes over from the one before.
    pub fn one_relay_port(&self) {
        let port = self.api.port() + 2;
        self.relay_ports(port, port);
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    pub fn keeper(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_bifrost"));
        command
            .args(["serve", "--zone", ZONE, "--allow", "tag:fleet"])
            .args(["--listen", &self.api.to_string()])
            .args(["--proxy-port", &self.proxy.port().to_string()])
            .arg("--state")
            .arg(self.path("state"))
            .arg("--runtime")
            .arg(self.path("run"))
            .arg("--upstreamer")
            .arg(&self.upstreamer)
            .arg("--tailscale-socket")
            .arg(self.path("tailscaled"))
            .args(&self.more)
            .stdin(Stdio::null());
        command
    }

    pub fn start_keeper(&mut self) {
        let log = File::options()
            .create(true)
            .append(true)
            .open(self.path("keeper.log"))
            .unwrap();
        let mut command = self.keeper();
        command.stdout(log.try_clone().unwrap()).stderr(log);
        self.keeper = Some(command.spawn().unwrap());
        let healthy = || {
            self.call("GET", "/healthz", None)
                .is_some_and(|a| a.body == "ok")
        };
        assert!(within(15, healthy), "no keeper: {}", self.keeper_log());
    }

    pub fn keeper_log(&self) -> String {
        std::fs::read_to_string(self.path("keeper.log")).unwrap_or_default()
    }

    /// Stops the keeper, and says whether it ended well.
    pub fn stop_keeper(&mut self) -> bool {
        let Some(mut keeper) = self.keeper.take() else {
            return true;
        };
        signal(keeper.id(), Signal::TERM);
        keeper.wait().unwrap().success()
    }

    /// Waits for the keeper to end by itself, and says whether it ended well.
    pub fn keeper_ends(&mut self) -> bool {
        self.keeper.take().unwrap().wait().unwrap().success()
    }

    pub fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_bifrost"));
        command
            .args(args)
            .env_remove("BIFROST_URL")
            .env("XDG_CONFIG_HOME", self.path("config"))
            .env("XDG_STATE_HOME", self.path("home"))
            .stdin(Stdio::null());
        command
    }

    /// Runs `bifrost` until both of its pipes are closed.
    pub fn bifrost(&self, args: &[&str]) -> Said {
        Said::from(self.command(args).output().unwrap())
    }

    /// Opens a bridge to `port`, and returns its host.
    pub fn open(&self, port: u16, args: &[&str]) -> String {
        let port = port.to_string();
        let said = self.bifrost(&[&["open", &port], args].concat());
        assert!(said.ok, "{}\n{}", said.err, self.keeper_log());
        said.host()
    }

    /// A request from the internet, by a visitor at 192.0.2.1.
    pub fn get(&self, host: &str) -> Answer {
        self.get_as(host, "192.0.2.1", &[])
    }

    /// The status a visitor gets within a second, if any.
    pub fn status_soon(&self, host: &str) -> Option<u16> {
        let request = format!(
            "GET / HTTP/1.1\r\nHost: {host}\r\nX-Real-IP: 192.0.2.1\r\nConnection: close\r\n\r\n"
        );
        let answer = exchange_within(Duration::from_secs(1), self.proxy, &request);
        answer.ok().map(|answer| answer.status)
    }

    /// A request by a visitor at `ip`, with more header lines.
    pub fn get_as(&self, host: &str, ip: &str, headers: &[&str]) -> Answer {
        self.ask_as(host, ip, "GET /page", headers, "")
    }

    /// A request by a visitor at `ip` for a method and a path, with more header lines and a body.
    pub fn ask_as(&self, host: &str, ip: &str, what: &str, headers: &[&str], body: &str) -> Answer {
        let headers: String = headers.iter().map(|line| format!("{line}\r\n")).collect();
        let length = match body.len() {
            0 => String::new(),
            length => format!("Content-Length: {length}\r\n"),
        };
        let request = format!(
            "{what} HTTP/1.1\r\nHost: {host}\r\nX-Real-IP: {ip}\r\nConnection: close\r\n\
             {headers}{length}\r\n{body}"
        );
        exchange(self.proxy, &request).unwrap()
    }

    /// A request to the keeper's api, or nothing if it does not answer.
    pub fn call(&self, method: &str, path: &str, body: Option<Value>) -> Option<Answer> {
        let body = body.map(|body| body.to_string()).unwrap_or_default();
        let kind = "application/json";
        self.call_as(method, path, &self.api.to_string(), kind, &body)
    }

    pub fn call_as(
        &self,
        method: &str,
        path: &str,
        host: &str,
        kind: &str,
        body: &str,
    ) -> Option<Answer> {
        let request = format!(
            "{method} {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\
             Content-Type: {kind}\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        exchange(self.api, &request).ok()
    }

    /// The bridges there are, as the api lists them.
    pub fn bridges(&self) -> Vec<Value> {
        let answer = self.call("GET", "/api/bridges", None).unwrap();
        let mut list: Value = serde_json::from_str(&answer.body).unwrap();
        serde_json::from_value(list["bridges"].take()).unwrap()
    }

    /// The processes of the relays that serve this keeper's bridges.
    pub fn relays(&self) -> Vec<u32> {
        let url = format!("http://{}", self.api);
        let relays = processes().into_iter();
        relays
            .filter(|(_, line)| line.contains(" relay ") && line.contains(&url))
            .map(|(pid, _)| pid)
            .collect()
    }

    pub fn kill_relays(&self) {
        for pid in self.relays() {
            signal(pid, Signal::KILL);
        }
        assert!(within(5, || self.relays().is_empty()));
    }
}

impl Drop for World {
    fn drop(&mut self) {
        for pid in self.relays() {
            signal(pid, Signal::KILL);
        }
        self.stop_keeper();
        if std::thread::panicking() {
            eprintln!("the keeper said:\n{}", self.keeper_log());
        }
    }
}

/// What a command said.
#[derive(Debug)]
pub struct Said {
    pub ok: bool,
    pub out: String,
    pub err: String,
}

impl From<Output> for Said {
    fn from(output: Output) -> Self {
        Self {
            ok: output.status.success(),
            out: String::from_utf8(output.stdout).unwrap(),
            err: String::from_utf8(output.stderr).unwrap(),
        }
    }
}

impl Said {
    /// The host of the address on stdout, which has nothing else on it.
    pub fn host(&self) -> String {
        let host = self.out.strip_prefix("https://");
        let host = host.and_then(|host| host.strip_suffix('\n')).unwrap();
        assert!(!host.contains(['/', '\n', ' ']), "{host:?}");
        host.to_owned()
    }

    /// The password on stderr.
    pub fn password(&self) -> String {
        let (_, rest) = self.err.split_once("password ").unwrap();
        rest.split_once(',').unwrap().0.to_owned()
    }
}

/// An answer to a request, with its headers but `Date`, sorted.
#[derive(Debug, PartialEq, Eq)]
pub struct Answer {
    pub status: u16,
    pub headers: Vec<String>,
    pub body: String,
}

impl Answer {
    /// The value of the header `name`, in lowercase like the header itself.
    pub fn header(&self, name: &str) -> Option<&str> {
        let mut lines = self.headers.iter();
        lines.find_map(|line| line.strip_prefix(name)?.strip_prefix(": "))
    }
}

/// Sends `request` and reads until the other side closes.
pub fn exchange(to: SocketAddr, request: &str) -> std::io::Result<Answer> {
    exchange_within(Duration::from_secs(30), to, request)
}

fn exchange_within(patience: Duration, to: SocketAddr, request: &str) -> std::io::Result<Answer> {
    let mut stream = TcpStream::connect(to)?;
    stream.set_read_timeout(Some(patience))?;
    stream.write_all(request.as_bytes())?;
    let mut answer = Vec::new();
    stream.read_to_end(&mut answer)?;
    let answer = String::from_utf8_lossy(&answer);
    let (head, body) = answer
        .split_once("\r\n\r\n")
        .ok_or(std::io::ErrorKind::UnexpectedEof)?;
    let mut lines = head.lines();
    let status = lines.next().and_then(|line| line.split(' ').nth(1));
    let mut headers: Vec<String> = lines
        .map(str::to_ascii_lowercase)
        .filter(|line| !line.starts_with("date:"))
        .collect();
    headers.sort();
    Ok(Answer {
        status: status.unwrap().parse().unwrap(),
        headers,
        body: body.to_owned(),
    })
}

/// How a [`Service`] behaves.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Answers with the Host, the path and the Authorization it was asked with, and echoes on an
    /// upgraded connection.
    Plain,
    /// Refuses a Host other than localhost, as development servers do.
    Picky,
}

/// A small HTTP service.
pub struct Service {
    pub port: u16,
}

impl Service {
    pub fn start() -> Self {
        Self::on("127.0.0.1:0", Kind::Plain)
    }

    pub fn on(address: &str, kind: Kind) -> Self {
        let listener = TcpListener::bind(address).unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                std::thread::spawn(move || serve(stream, kind));
            }
        });
        Self { port }
    }
}

fn serve(mut stream: TcpStream, kind: Kind) -> Option<()> {
    let mut reader = BufReader::new(stream.try_clone().ok()?);
    let (mut path, mut host, mut upgrade) = (String::new(), String::new(), false);
    let mut authorization = String::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).ok()? == 0 {
            return None;
        }
        let line = line.trim_end();
        match line.split_once(": ") {
            Some((name, value)) if name.eq_ignore_ascii_case("host") => value.clone_into(&mut host),
            Some((name, _)) if name.eq_ignore_ascii_case("upgrade") => upgrade = true,
            Some((name, value)) if name.eq_ignore_ascii_case("authorization") => {
                authorization = format!(" with {value}");
            }
            None if line.is_empty() => break,
            None => line.split(' ').nth(1)?.clone_into(&mut path),
            Some(_) => {}
        }
    }
    if upgrade {
        let switch =
            "HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: echo\r\n\r\n";
        stream.write_all(switch.as_bytes()).ok()?;
        std::io::copy(&mut reader, &mut stream).ok()?;
        return Some(());
    }
    let (status, body) = match kind == Kind::Picky && !host.starts_with("localhost:") {
        true => (403, "blocked host".to_owned()),
        false => (200, format!("{path} of {host}{authorization}")),
    };
    let answer = format!(
        "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(answer.as_bytes()).ok()
}

/// An upgraded connection through the proxy, as a websocket is.
pub struct Tunnel(TcpStream);

impl Tunnel {
    pub fn open(world: &World, host: &str) -> Self {
        Self::ask(world, host, "").unwrap()
    }

    /// A tunnel asked for with one more header line, or none if it is refused.
    pub fn ask(world: &World, host: &str, header: &str) -> Option<Self> {
        let mut stream = TcpStream::connect(world.proxy).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(30)))
            .unwrap();
        let request = format!(
            "GET /socket HTTP/1.1\r\nHost: {host}\r\nConnection: Upgrade\r\nUpgrade: echo\r\n\
             {header}\r\n"
        );
        stream.write_all(request.as_bytes()).unwrap();
        let mut head = Vec::new();
        let mut byte = [0];
        while !head.ends_with(b"\r\n\r\n") {
            stream.read_exact(&mut byte).unwrap();
            head.push(byte[0]);
        }
        head.starts_with(b"HTTP/1.1 101 ").then_some(Self(stream))
    }

    pub fn echoes(&mut self) -> bool {
        let mut back = [0; 4];
        self.0.write_all(b"ping").is_ok()
            && self.0.read_exact(&mut back).is_ok()
            && back == *b"ping"
    }

    /// How long it takes until the other side cuts the connection.
    pub fn cut_after(&mut self) -> Duration {
        let start = Instant::now();
        let mut rest = Vec::new();
        if let Err(error) = self.0.read_to_end(&mut rest) {
            assert_eq!(error.kind(), std::io::ErrorKind::ConnectionReset);
        }
        start.elapsed()
    }
}

/// Whether `holds` comes true within so many seconds.
pub fn within(seconds: u64, mut holds: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(seconds);
    loop {
        if holds() {
            return true;
        }
        if Instant::now() > deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

pub fn signal(pid: u32, signal: Signal) {
    let _ = kill_process(Pid::from_raw(pid.cast_signed()).unwrap(), signal);
}

/// Every process and its command line.
pub fn processes() -> Vec<(u32, String)> {
    if Path::new("/proc/self/cmdline").exists() {
        let all = std::fs::read_dir("/proc").unwrap().flatten();
        let pids = all.filter_map(|entry| entry.file_name().to_str()?.parse::<u32>().ok());
        return pids
            .filter_map(|pid| {
                let line = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
                Some((pid, String::from_utf8_lossy(&line).replace('\0', " ")))
            })
            .collect();
    }
    // and not ps, which is setuid, so no sandbox on macos lets it run
    let output = Command::new("/usr/bin/pgrep").args(["-fl", "."]).output();
    let lines = String::from_utf8_lossy(&output.unwrap().stdout).into_owned();
    let lines = lines.lines().filter_map(|line| line.trim().split_once(' '));
    lines
        .filter_map(|(pid, line)| Some((pid.parse().ok()?, line.to_owned())))
        .collect()
}
