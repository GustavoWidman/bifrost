//! The bridges of a tailnet, written down and served. Every change goes through one place, which
//! has the ledger on disk and the proxy at work on it before it says that it is done.

use std::collections::BTreeMap;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::net::SocketAddr;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use jiff::{SignedDuration, Timestamp};
use tokio::net::TcpStream;
use tokio::sync::{Mutex, Notify};
use tokio::time::{sleep, timeout};

use crate::api;
use crate::ledger::{Ask, Bridge, Heard, Ledger, Limit, Refused, Term};
use crate::name::{Name, Zones};
use crate::password::PasswordHash;
use crate::proxy::{self, Reload, Upstreamer};
use crate::range::Range;
use crate::rule::Rule;

/// How long a relay may take to accept a connection.
const REACH: Duration = Duration::from_secs(2);
/// How long to wait before a change nobody asked for, such as an expiry, is tried again.
const RETRY: Duration = Duration::from_secs(5);
/// The longest sleep of the timer, after which it notices a clock that was set.
const NAP: SignedDuration = SignedDuration::from_secs(60);
/// The access log is emptied when it passes this many bytes.
const LOG_BYTES: u64 = 16 << 20;
const LOG_CHECK: Duration = Duration::from_secs(10);

/// Why a request came to nothing. No state changed.
#[derive(Debug)]
pub enum Fault {
    Refused(Refused),
    /// Nothing accepts a connection where a machine's new relay should.
    Unreachable(SocketAddr),
    /// The keeper or its proxy failed.
    Broken(String),
}

impl From<Refused> for Fault {
    fn from(refused: Refused) -> Self {
        Self::Refused(refused)
    }
}

#[derive(Clone, Debug)]
pub struct Settings {
    pub zones: Zones,
    pub limit: Limit,
    /// Where the ledger is kept.
    pub ledger: PathBuf,
    pub access_log: PathBuf,
    /// Where the proxy asks who may cross a bridge with a password.
    pub door: SocketAddr,
    pub upstreamer: Upstreamer,
}

pub struct Keeper {
    pub settings: Settings,
    state: Mutex<State>,
    /// The passwords of the bridges the proxy serves. A change holds the state until the proxy has
    /// it, and the proxy asks about requests meanwhile.
    locks: RwLock<Locks>,
    /// Wakes the timer when a lease may end sooner than it knew.
    changed: Notify,
    /// Says that the proxy takes no more changes.
    lost: Notify,
}

type Locks = BTreeMap<Name, PasswordHash>;

fn locks(ledger: &Ledger) -> Locks {
    let bridges = ledger.bridges();
    bridges
        .filter_map(|bridge| Some((bridge.name.clone(), bridge.password.clone()?)))
        .collect()
}

struct State {
    ledger: Ledger,
    heard: Heard,
    /// The config the proxy was last known to serve.
    config: String,
    /// The time that config is right for: relays that went silent since are not in it.
    rendered: Timestamp,
}

impl Keeper {
    /// Reads the ledger and writes the config the proxy is to start with. Every relay counts as
    /// heard of, and has until it would be down to say so.
    pub fn load(settings: Settings) -> Result<Self, String> {
        let written = read(&settings.ledger)?;
        let now = Timestamp::now();
        let mut ledger = written.clone();
        ledger.expire(now);
        if ledger != written {
            write_ledger(&settings.ledger, &ledger)?;
        }
        let heard = Heard::all(&ledger, now);
        let config = render(&settings, &ledger, &heard, now);
        write(&settings.upstreamer.config, config.as_bytes(), false)?;
        Ok(Self {
            settings,
            locks: RwLock::new(locks(&ledger)),
            state: Mutex::new(State {
                ledger,
                heard,
                config,
                rendered: now,
            }),
            changed: Notify::new(),
            lost: Notify::new(),
        })
    }

    /// Opens a bridge to a relay the keeper can reach. Says whether the bridge kept the relay it
    /// had, which then has to be reachable too.
    pub async fn open(self: &Arc<Self>, ask: Ask) -> Result<(api::Bridge, bool), Fault> {
        let asking = ask.relay;
        if !reaches(asking).await {
            return Err(Fault::Unreachable(asking));
        }
        let alive = {
            let state = self.state.lock().await;
            state
                .ledger
                .found(&ask.node, &ask.place, ask.name.as_ref())
                .filter(|bridge| state.heard.live(bridge, Timestamp::now()))
                .and_then(Bridge::relay)
        };
        let alive = match alive {
            Some(relay) if relay != asking && reaches(relay).await => Some(relay),
            _ => None,
        };
        let mut spare = Name::random().map_err(Fault::Broken)?;
        self.change(move |next| {
            while next.ledger.get(&spare).is_some() {
                spare = Name::random().map_err(Fault::Broken)?;
            }
            let bridge = next.ledger.open(ask, spare, alive, next.now)?.clone();
            let kept = bridge.relay() != Some(asking);
            if !kept {
                next.heard.hear(asking, next.now);
            }
            Ok((next.show(&bridge), kept))
        })
        .await
    }

    /// Until when `relay` serves `name`, or nothing when it is to stop. A relay that was down
    /// serves again once the keeper reaches it. `lan` is where the machine's network is seen now.
    pub async fn beat(
        self: &Arc<Self>,
        name: Name,
        relay: SocketAddr,
        lan: Vec<Range>,
    ) -> Result<Option<Timestamp>, Fault> {
        let (until, live, moved) = {
            let mut state = self.state.lock().await;
            let now = Timestamp::now();
            let until = state.ledger.beat(&name, relay, now);
            let bridge = state.ledger.get(&name);
            let live = bridge.is_some_and(|bridge| state.heard.live(bridge, now));
            let rule = bridge.and_then(|bridge| bridge.only.as_ref());
            let moved = rule.is_some_and(|rule| rule.moved(&lan).is_some());
            if until.is_some() && live {
                state.heard.hear(relay, now);
            }
            (until, live, moved)
        };
        if until.is_none() || (live && !moved) {
            return Ok(until);
        }
        let live = live || reaches(relay).await;
        self.change(move |next| {
            let until = next.ledger.beat(&name, relay, next.now);
            if until.is_some() {
                next.ledger.follow_lan(&name, &lan);
                if live {
                    next.heard.hear(relay, next.now);
                }
            }
            Ok(until)
        })
        .await
    }

    pub async fn extend(self: &Arc<Self>, name: Name, term: Term) -> Result<api::Bridge, Fault> {
        self.change(move |next| {
            let bridge = next.ledger.extend(&name, term, next.now)?.clone();
            Ok(next.show(&bridge))
        })
        .await
    }

    pub async fn close(self: &Arc<Self>, name: Name) -> Result<(), Fault> {
        self.change(move |next| Ok(next.ledger.close(&name)?)).await
    }

    /// Every bridge that is open.
    pub async fn bridges(&self) -> Vec<api::Bridge> {
        let state = self.state.lock().await;
        let now = Timestamp::now();
        let open = state.ledger.bridges().filter(|bridge| bridge.until > now);
        open.map(|bridge| show(&self.settings.zones, &state.heard, bridge, now))
            .collect()
    }

    /// Whether `password` is the one of the bridge `name`.
    pub fn opens(&self, name: &Name, password: &str) -> bool {
        let locks = self.locks.read().expect("no writer panics");
        locks.get(name).is_some_and(|hash| hash.is_of(password))
    }

    /// Waits until nobody knows what the proxy serves. Only a new one is sure to serve the bridges
    /// there are.
    pub async fn lost(&self) {
        self.lost.notified().await;
    }

    /// Whether `name` is an open bridge.
    pub async fn holds(&self, name: &Name) -> bool {
        let state = self.state.lock().await;
        let bridge = state.ledger.get(name);
        bridge.is_some_and(|bridge| bridge.until > Timestamp::now())
    }

    /// Closes bridges as their leases end, and turns away from relays as they go silent.
    pub async fn tend(self: Arc<Self>) {
        loop {
            let next = self.next_event().await;
            let left = next.duration_since(Timestamp::now()).min(NAP);
            // an event in the past leaves nothing to wait for
            let left = Duration::try_from(left).unwrap_or_default();
            tokio::select! {
                () = sleep(left) => {}
                () = self.changed.notified() => continue,
            }
            if let Err(fault) = self.change(|_| Ok(())).await {
                eprintln!("bifrost: cannot take down what is over: {fault}");
                sleep(RETRY).await;
            }
        }
    }

    /// When the next lease ends or the next relay counts as down.
    async fn next_event(&self) -> Timestamp {
        let state = self.state.lock().await;
        let leases = state.ledger.bridges().map(|bridge| bridge.until);
        let relays = state.ledger.bridges();
        let relays = relays.filter_map(|bridge| state.heard.silent_at(bridge));
        // the config has the ones before as down already
        let relays = relays.filter(|at| *at > state.rendered);
        leases.chain(relays).min().unwrap_or(Timestamp::MAX)
    }

    /// Empties the access log whenever it has grown too long.
    pub async fn trim(self: Arc<Self>) {
        let path = &self.settings.access_log;
        loop {
            sleep(LOG_CHECK).await;
            if fs::metadata(path).is_ok_and(|log| log.len() > LOG_BYTES) {
                // the proxy appends, so its next line lands at the start
                let emptied = OpenOptions::new().write(true).open(path);
                if let Err(error) = emptied.and_then(|log| log.set_len(0)) {
                    eprintln!("bifrost: cannot empty {}: {error}", path.display());
                }
            }
        }
    }

    /// Makes one change, together with the expiries that are due. It is done when the proxy
    /// serves it, and undone if any part of it fails. It runs to its end even when the caller
    /// goes away.
    async fn change<T: Send + 'static>(
        self: &Arc<Self>,
        step: impl FnOnce(&mut Next) -> Result<T, Fault> + Send + 'static,
    ) -> Result<T, Fault> {
        let keeper = Arc::clone(self);
        let task = tokio::spawn(async move {
            let mut state = keeper.state.lock().await;
            let mut next = Next {
                ledger: state.ledger.clone(),
                heard: state.heard.clone(),
                now: Timestamp::now(),
                zones: keeper.settings.zones.clone(),
            };
            next.ledger.expire(next.now);
            let done = step(&mut next)?;
            next.heard.follow(&next.ledger);
            keeper.settle(&mut state, next).await?;
            keeper.changed.notify_one();
            Ok(done)
        });
        task.await
            .unwrap_or_else(|error| Err(Fault::Broken(format!("the keeper failed: {error}"))))
    }

    /// Takes `next` for the state, on disk and in the proxy, or leaves both as they were.
    async fn settle(&self, state: &mut State, next: Next) -> Result<(), Fault> {
        let Settings {
            ledger: path,
            upstreamer,
            ..
        } = &self.settings;
        let config = render(&self.settings, &next.ledger, &next.heard, next.now);
        let moved = next.ledger != state.ledger;
        let done = async {
            if moved {
                write_ledger(path, &next.ledger)?;
            }
            if config != state.config {
                write(&upstreamer.config, config.as_bytes(), false)?;
                upstreamer.reload().await.map_err(|failure| {
                    let reason = match failure {
                        Reload::Refused(reason) => reason,
                        Reload::Unsure(reason) => {
                            self.lost.notify_one();
                            reason
                        }
                    };
                    format!("the proxy did not take the change: {reason}")
                })?;
            }
            Ok(())
        };
        let done: Result<(), String> = done.await;
        if let Err(error) = done {
            let undone = [
                write_ledger(path, &state.ledger),
                write(&upstreamer.config, state.config.as_bytes(), false),
            ];
            for error in undone.into_iter().filter_map(Result::err) {
                eprintln!("bifrost: cannot undo a change that failed: {error}");
            }
            return Err(Fault::Broken(error));
        }
        *self.locks.write().expect("no writer panics") = locks(&next.ledger);
        state.ledger = next.ledger;
        state.heard = next.heard;
        state.config = config;
        state.rendered = next.now;
        Ok(())
    }
}

impl fmt::Display for Fault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused(refused) => refused.fmt(f),
            Self::Unreachable(relay) => write!(f, "nothing answers on {relay}"),
            Self::Broken(error) => f.write_str(error),
        }
    }
}

/// The state a change works on.
struct Next {
    ledger: Ledger,
    heard: Heard,
    now: Timestamp,
    zones: Zones,
}

impl Next {
    fn show(&self, bridge: &Bridge) -> api::Bridge {
        show(&self.zones, &self.heard, bridge, self.now)
    }
}

fn show(zones: &Zones, heard: &Heard, bridge: &Bridge, now: Timestamp) -> api::Bridge {
    // tailnet devices look like strangers in the public zone, which is of no use to a bridge that
    // is for them alone
    let inner = bridge.only.as_ref().is_some_and(Rule::is_tailnet_alone);
    let zone = zones.tailnet.as_ref().filter(|_| inner);
    api::Bridge {
        name: bridge.name.clone(),
        url: zone.unwrap_or(&zones.public).url(&bridge.name),
        node: bridge.node.clone(),
        place: bridge.place.clone(),
        opened: bridge.opened,
        until: bridge.until,
        live: heard.live(bridge, now),
        protected: bridge.password.is_some(),
        only: bridge.only.as_ref().map(Rule::show),
    }
}

/// Whether something accepts a connection at `relay`.
pub async fn reaches(relay: SocketAddr) -> bool {
    matches!(timeout(REACH, TcpStream::connect(relay)).await, Ok(Ok(_)))
}

fn render(settings: &Settings, ledger: &Ledger, heard: &Heard, now: Timestamp) -> String {
    proxy::render(
        &settings.zones,
        settings.upstreamer.listen,
        &settings.access_log,
        settings.door,
        ledger,
        |bridge| heard.live(bridge, now),
    )
}

/// The ledger at `path`, empty when there is none yet.
fn read(path: &Path) -> Result<Ledger, String> {
    let at = |error: String| {
        format!(
            "cannot read the bridges in {}: {error}. repair the file, or move it away to start \
             with none",
            path.display()
        )
    };
    match fs::read(path) {
        Ok(json) => serde_json::from_slice(&json).map_err(|error| at(error.to_string())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Ledger::default()),
        Err(error) => Err(at(error.to_string())),
    }
}

fn write_ledger(path: &Path, ledger: &Ledger) -> Result<(), String> {
    let mut json = serde_json::to_vec_pretty(ledger).expect("a ledger is plain data");
    json.push(b'\n');
    write(path, &json, true)
}

/// Replaces the file at `path` in one step, readable by its owner alone as it may hold password
/// hashes. With `durable`, it is still there after a power cut.
fn write(path: &Path, bytes: &[u8], durable: bool) -> Result<(), String> {
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(".new");
    let temporary = PathBuf::from(temporary);
    let replace = || -> io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&temporary)?;
        file.write_all(bytes)?;
        if durable {
            file.sync_all()?;
        }
        fs::rename(&temporary, path)?;
        match path.parent() {
            Some(directory) if durable => File::open(directory)?.sync_all(),
            _ => Ok(()),
        }
    };
    replace().map_err(|error| format!("cannot write {}: {error}", path.display()))
}
