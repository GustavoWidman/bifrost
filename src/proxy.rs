//! The upstreamer that serves the bridges: its config, and the process.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use rustix::process::{Pid, Signal, kill_process};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio::process::{Child, Command};
use tokio::time::{Instant, sleep, timeout};

use crate::door;
use crate::ledger::{Bridge, HostHeader, Ledger, Place};
use crate::name::{OWN, Zones};

const STANDING: Page = Page {
    html: include_str!("pages/standing.html"),
    text: "the bridge stands.\n",
};
const NONE: Page = Page {
    html: include_str!("pages/none.html"),
    text: "no bridge here. it closed, or it never was.\n",
};
const GONE: Page = Page {
    html: include_str!("pages/gone.html"),
    text: "the bridge is here, and nothing answers at its far end.\n",
};

/// How long the proxy may take to accept its first connection.
const START: Duration = Duration::from_secs(10);
/// How long a reload may take. It is over in milliseconds unless the proxy hangs.
const RELOAD: Duration = Duration::from_secs(20);
/// How long the proxy may take to stop. It gives open requests a second itself.
const STOP: Duration = Duration::from_secs(3);

/// An answer the proxy gives by itself.
struct Page {
    html: &'static str,
    text: &'static str,
}

impl Page {
    /// The steps that answer with the page, or with its text to a client that takes no html.
    fn steps(&self) -> Value {
        json!([
            {
                "when": {"header": {"Accept": "*text/html*"}},
                "routes": [
                    {"headers": {"Content-Type": "text/html; charset=utf-8"}},
                    {"respond": {"body": literal(self.html)}},
                ],
            },
            {"headers": {"Content-Type": "text/plain; charset=utf-8"}},
            {"respond": {"body": literal(self.text)}},
        ])
    }
}

/// `text` as a template that expands to it.
fn literal(text: &str) -> String {
    text.replace('{', "{{").replace('}', "}}")
}

/// The config that serves `ledger` in `zones` on `listen`. A bridge that is not `live` answers
/// that its far end is gone, without a connection to it. One with a password has its `door`. Whoever may not cross a bridge gets what
/// a name without one gets, and nothing that tells the two apart.
pub fn render(
    zones: &Zones,
    listen: SocketAddr,
    access_log: &Path,
    door: SocketAddr,
    ledger: &Ledger,
    live: impl Fn(&Bridge) -> bool,
) -> String {
    let host = |label: &str| json!({"value": "{host}", "in": zones.hosts(label)});
    let mut routes = vec![json!({"name": OWN, "when": host(OWN), "routes": STANDING.steps()})];
    routes.extend(ledger.bridges().map(|bridge| {
        let name = bridge.name.as_str();
        let when = match &bridge.only {
            Some(rule) => json!({"all": [
                host(name),
                {"value": "{remote_host}", "regex": rule.regex()},
            ]}),
            None => host(name),
        };
        match bridge.relay().filter(|_| live(bridge)) {
            Some(relay) => {
                json!({"name": name, "when": when, "routes": crossing(bridge, relay, door)})
            }
            None => json!({"name": name, "when": when, "error": 502}),
        }
    }));
    // names get scanned, as the zone's wildcard record answers for every one
    routes.push(json!({"limit": {"rate": "5/s", "burst": 20}}));
    routes.push(json!({"error": 404}));
    let config = json!({
        "version": 1,
        "workers": 2,
        "listen": {"http": [listen], "https": []},
        "trustedProxies": {"from": ["127.0.0.1"], "header": "X-Real-IP"},
        // an open websocket would hold a stop for all of it, with every bridge down meanwhile
        "timeouts": {"shutdown": "1s"},
        "sites": [{
            "name": "bridges",
            "hosts": zones.hosts("*"),
            "accessLog": access_log,
            "headers": {"X-Robots-Tag": "noindex, nofollow"},
            "routes": routes,
            "errors": [
                {"status": [404], "routes": NONE.steps()},
                {"status": [502, 503, 504], "routes": GONE.steps()},
            ],
        }],
    });
    format!("{config:#}\n")
}

/// The steps of a bridge whose relay is there.
fn crossing(bridge: &Bridge, relay: SocketAddr, door: SocketAddr) -> Vec<Value> {
    let mut steps = Vec::new();
    if bridge.password.is_some() {
        let headers = json!({door::NAME: bridge.name.as_str()});
        steps.push(json!({
            "when": {"path": [door::PATH, format!("{}/*", door::PATH)]},
            "proxy": {"to": format!("http://{door}"), "headers": headers},
        }));
        steps.push(json!({"forwardAuth": {
            "to": format!("http://{door}{}", door::CHECK),
            "headers": headers,
            "copyHeaders": ["Authorization"],
        }}));
    }
    let mut headers = json!({"X-Forwarded-Proto": "https"});
    if let (HostHeader::Local, Place::Port(port)) = (bridge.host, &bridge.place) {
        headers["Host"] = json!(format!("localhost:{port}"));
    }
    steps.push(json!({"proxy": {"to": format!("http://{relay}"), "headers": headers}}));
    steps
}

/// How to start the proxy and to speak to it.
#[derive(Clone, Debug)]
pub struct Upstreamer {
    pub program: PathBuf,
    pub listen: SocketAddr,
    pub config: PathBuf,
    pub socket: PathBuf,
}

/// Why a reload failed.
#[derive(Debug)]
pub enum Reload {
    /// The proxy goes on with the config it had.
    Refused(String),
    /// Nobody knows which config the proxy has.
    Unsure(String),
}

/// The proxy's process. It is killed when this is dropped.
pub struct Running(Child);

impl Upstreamer {
    /// Starts the proxy and waits until it accepts connections. Call it on the main thread: on
    /// Linux the proxy dies with the thread that started it.
    pub async fn start(&self) -> Result<Running, String> {
        let program = self.program.display();
        // two upstreamers can share one address, and one left from an earlier keeper would go on
        // to serve bridges that are closed
        if TcpStream::connect(self.listen).await.is_ok() {
            return Err(format!(
                "something answers on {} already, where the proxy is to listen. stop it, then \
                 start again",
                self.listen
            ));
        }
        let mut command = Command::new(&self.program);
        command
            .arg("run")
            .arg("--config")
            .arg(&self.config)
            .arg("--reload-socket")
            .arg(&self.socket)
            .stdin(Stdio::null())
            .kill_on_drop(true);
        #[cfg(target_os = "linux")]
        // SAFETY: the closure makes one system call, which is safe between fork and exec
        unsafe {
            command.pre_exec(|| {
                rustix::process::set_parent_process_death_signal(Some(Signal::TERM))
                    .map_err(Into::into)
            });
        }
        let child = command
            .spawn()
            .map_err(|error| format!("cannot start {program}: {error}"))?;
        let mut running = Running(child);
        let deadline = Instant::now() + START;
        while TcpStream::connect(self.listen).await.is_err() {
            if let Ok(Some(status)) = running.0.try_wait() {
                return Err(format!("{program} stopped as it started: {status}"));
            }
            if Instant::now() > deadline {
                return Err(format!(
                    "{program} accepts no connection on {} after {} seconds",
                    self.listen,
                    START.as_secs()
                ));
            }
            sleep(Duration::from_millis(20)).await;
        }
        Ok(running)
    }

    /// Has the proxy read its config again, and waits until it serves it.
    pub async fn reload(&self) -> Result<(), Reload> {
        let output = Command::new(&self.program)
            .arg("reload")
            .arg("--reload-socket")
            .arg(&self.socket)
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output();
        let output = timeout(RELOAD, output)
            .await
            .map_err(|_| Reload::Unsure("it did not answer".to_owned()))?
            .map_err(|error| Reload::Unsure(error.to_string()))?;
        let reason = || String::from_utf8_lossy(&output.stderr).trim().to_owned();
        match output.status.code() {
            Some(0) => Ok(()),
            Some(1) => Err(Reload::Refused(reason())),
            _ => Err(Reload::Unsure(reason())),
        }
    }
}

impl Running {
    /// Waits for the proxy to end by itself.
    pub async fn ended(&mut self) -> std::io::Result<ExitStatus> {
        self.0.wait().await
    }

    /// Stops the proxy, by force if it takes too long.
    pub async fn stop(mut self) {
        let pid = self.0.id().and_then(|id| Pid::from_raw(id.cast_signed()));
        if let Some(pid) = pid {
            let _ = kill_process(pid, Signal::TERM);
        }
        if timeout(STOP, self.0.wait()).await.is_err() {
            let _ = self.0.kill().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use jiff::Timestamp;

    use super::*;
    use crate::ledger::{Ask, Limit, Place};
    use crate::name::Name;
    use crate::password;
    use crate::rule::Rule;

    fn add(ledger: &mut Ledger, name: &str, port: u16, change: impl FnOnce(&mut Ask)) {
        let mut ask = Ask {
            node: "laptop".to_owned(),
            place: Place::Port(port),
            relay: SocketAddr::from(([100, 64, 0, 2], port + 40_000)),
            name: Some(name.parse().unwrap()),
            term: Limit(60).term(None).unwrap(),
            password: None,
            host: HostHeader::Public,
            only: None,
        };
        change(&mut ask);
        let spare = Name::random().unwrap();
        ledger
            .open(ask, spare, None, Timestamp::UNIX_EPOCH)
            .unwrap();
    }

    fn routes(ledger: &Ledger, live: impl Fn(&Bridge) -> bool) -> Value {
        let zones = Zones {
            public: "preview.example.com".parse().unwrap(),
            tailnet: Some("tail.example.com".parse().unwrap()),
        };
        let listen = "127.0.0.1:45734".parse().unwrap();
        let door = "127.0.0.1:45000".parse().unwrap();
        let log = Path::new("/run/access.log");
        let config = render(&zones, listen, log, door, ledger, live);
        let mut config: Value = serde_json::from_str(&config).unwrap();
        config["sites"][0]["routes"].take()
    }

    fn route(routes: &Value, name: &str) -> Value {
        let mut all = routes.as_array().unwrap().iter();
        all.find(|route| route["name"] == name).unwrap().clone()
    }

    #[test]
    fn a_bridge_leads_its_host_to_its_relay() {
        let mut ledger = Ledger::default();
        add(&mut ledger, "plain", 3000, |_| {});
        assert_eq!(
            route(&routes(&ledger, |_| true), "plain"),
            json!({
                "name": "plain",
                "when": {"value": "{host}", "in": ["plain.preview.example.com", "plain.tail.example.com"]},
                "routes": [{"proxy": {
                    "to": "http://100.64.0.2:43000",
                    "headers": {"X-Forwarded-Proto": "https"},
                }}],
            })
        );
    }

    #[test]
    fn a_protected_bridge_asks_before_it_leads_anywhere() {
        let mut ledger = Ledger::default();
        let (_, hash) = password::mint().unwrap();
        add(&mut ledger, "locked", 3000, |ask| ask.password = Some(hash));
        let steps = route(&routes(&ledger, |_| true), "locked")["routes"].take();
        let headers = json!({"X-Bifrost-Name": "locked"});
        assert_eq!(
            steps[0],
            json!({
                "when": {"path": ["/.bifrost", "/.bifrost/*"]},
                "proxy": {"to": "http://127.0.0.1:45000", "headers": headers},
            })
        );
        assert_eq!(
            steps[1],
            json!({"forwardAuth": {
                "to": "http://127.0.0.1:45000/check",
                "headers": headers,
                "copyHeaders": ["Authorization"],
            }})
        );
        assert_eq!(steps[2]["proxy"]["to"], "http://100.64.0.2:43000");
    }

    #[test]
    fn a_local_host_is_the_services_own() {
        let mut ledger = Ledger::default();
        add(&mut ledger, "vite", 5173, |ask| {
            ask.host = HostHeader::Local
        });
        let route = route(&routes(&ledger, |_| true), "vite");
        assert_eq!(
            route["routes"][0]["proxy"]["headers"]["Host"],
            "localhost:5173"
        );
    }

    #[test]
    fn a_bridge_that_is_down_is_never_connected_to() {
        let mut ledger = Ledger::default();
        add(&mut ledger, "silent", 3000, |_| {});
        add(&mut ledger, "taken", 3001, |_| {});
        // the relay of `taken` listens where the relay of `heir` does now
        add(&mut ledger, "heir", 3002, |ask| ask.relay.set_port(43_001));
        let routes = routes(&ledger, |bridge| bridge.name.as_str() != "silent");
        for name in ["silent", "taken"] {
            let route = route(&routes, name);
            assert_eq!(route["error"], 502, "{route}");
            assert!(route.get("routes").is_none());
        }
        assert!(route(&routes, "heir")["routes"].is_array());
    }

    #[test]
    fn a_rule_is_part_of_when_a_route_holds_down_or_not() {
        let mut ledger = Ledger::default();
        let ranges = vec!["203.0.113.7".parse().unwrap()];
        let rule = Rule::new(false, ranges, vec![]).unwrap();
        add(&mut ledger, "inner", 3000, |ask| ask.only = Some(rule));
        for live in [true, false] {
            let when = route(&routes(&ledger, |_| live), "inner")["when"].take();
            assert_eq!(when["all"][0]["value"], "{host}");
            assert_eq!(
                when["all"][1],
                json!({"value": "{remote_host}", "regex": r"^(?:203\.0\.113\.7)$"})
            );
        }
    }

    #[test]
    fn braces_in_a_page_are_not_a_template() {
        assert_eq!(literal("a{color:red}"), "a{{color:red}}");
    }
}
