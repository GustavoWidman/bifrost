//! The `bifrost` command.

use std::io::{self, Write};
use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use clap::{Args, CommandFactory, Parser, Subcommand, ValueEnum, ValueHint};
use clap_complete::Shell;
use jiff::Timestamp;
use jiff::tz::TimeZone;
use tokio::signal::unix::{SignalKind, signal};

use crate::api;
use crate::client::{Client, Failure};
use crate::config::Config;
use crate::doctor;
use crate::door;
use crate::files::Files;
use crate::ledger::{HostHeader, Limit, NEVER, Place};
use crate::name::{Name, Zone, Zones};
use crate::program::{self, Program, Slot, plain};
use crate::range::Range;
use crate::relay::{self, Ended, Opening, Order, Runs};
use crate::server::{self, Options};
use crate::span;
use crate::whois::{self, Allow, Gate};

/// Open a bridge from the internet to a port or a folder of this machine, for two days unless you
/// say
#[derive(Parser)]
#[command(name = "bifrost", version, arg_required_else_help = true)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Make a port, a folder or a file of this machine public at https://<name>.<zone>
    Open(Open),
    /// List the open bridges of this machine, or of every machine with --all
    Ls {
        /// Every machine's bridges
        #[arg(long)]
        all: bool,
    },
    /// Give a bridge more time
    Extend {
        /// Its name or its url
        #[arg(value_name = "NAME", value_parser = Name::from_address)]
        name: Name,
        /// How long from now, like 6h, 90m, 2d or 1h30m, or ever; 48h without it, or less if the
        /// keeper allows no more
        #[arg(long = "for", value_name = "TIME", value_parser = span::parse)]
        seconds: Option<u64>,
    },
    /// Take bridges down now
    Close {
        /// Their names or their urls
        #[arg(value_name = "NAME", required = true, value_parser = Name::from_address)]
        names: Vec<Name>,
    },
    /// Follow the requests that cross a bridge
    Logs {
        /// Its name or its url
        #[arg(value_name = "NAME", value_parser = Name::from_address)]
        name: Name,
    },
    /// Check every step between the internet and this machine
    Doctor,
    /// Run the keeper, which holds the bridges of a tailnet
    Serve(Serve),
    /// Print shell completions
    Completions { shell: Shell },
    /// Its order comes on stdin. The keeper is there for whoever reads a list of processes.
    #[command(name = relay::COMMAND, hide = true)]
    Relay { keeper: String },
    #[command(name = program::WATCHER, hide = true)]
    Watcher { grace: u64 },
}

#[derive(Args)]
struct Open {
    /// The port of a service that listens on localhost, or a folder or a file, which needs no
    /// service
    #[arg(value_name = "PORT|PATH", value_hint = ValueHint::AnyPath)]
    place: String,
    /// The name to open it under, instead of a random one
    #[arg(long)]
    name: Option<Name>,
    /// How long, like 6h, 90m, 2d or 1h30m, or ever until it's closed; 48h without it, or less if
    /// the keeper allows no more
    #[arg(long = "for", value_name = "TIME", value_parser = span::parse)]
    seconds: Option<u64>,
    /// Ask visitors for a password, which is made up and printed
    #[arg(long)]
    password: bool,
    /// Let an address or a range cross, like 203.0.113.7 or 203.0.113.0/24, and nobody else but
    /// who the other flags let in; repeat it for several
    #[arg(long, value_name = "RANGE")]
    only: Vec<Range>,
    /// Let the devices of the tailnet cross, and nobody else but who the other flags let in
    #[arg(long)]
    tailscale: bool,
    /// Let the devices behind this machine's router cross, and nobody else but who the other
    /// flags let in
    #[arg(long)]
    lan: bool,
    /// Stay in the foreground, and close the bridge on Ctrl-C
    #[arg(long)]
    wait: bool,
    /// The Host a service gets: the bridge's, localhost, or whichever of the two it answers to
    #[arg(long, value_enum, default_value_t = HostChoice::Auto)]
    host_header: HostChoice,
    /// The command that runs the service, after --. It is started again when it ends, and stopped
    /// with all it started when the bridge closes
    #[arg(last = true, value_name = "COMMAND")]
    command: Vec<String>,
}

#[derive(Clone, Copy, ValueEnum)]
enum HostChoice {
    Auto,
    Public,
    Local,
}

#[derive(Args)]
struct Serve {
    /// The domain bridges are opened under, whose wildcard record leads to the proxy
    #[arg(long)]
    zone: Zone,
    /// A domain whose wildcard record leads to the proxy by the tailnet, for bridges that let
    /// tailnet devices cross; it may be the same one
    #[arg(long, value_name = "ZONE")]
    tailnet_zone: Option<Zone>,
    /// The tailnet address and port to serve the api on
    #[arg(long, value_name = "ADDRESS")]
    listen: SocketAddr,
    /// The port of 127.0.0.1 where the proxy in front hands over the requests for bridges
    #[arg(long, value_name = "PORT", default_value_t = 45734)]
    proxy_port: u16,
    /// A tag or a user whose machines are let in, like tag:fleet; repeat it for several
    #[arg(long, value_name = "TAG|USER", required = true)]
    allow: Vec<Allow>,
    /// The longest a bridge may be open, or ever to let one stay until it's closed
    #[arg(long, value_name = "TIME", default_value = "48h", value_parser = limit)]
    max: Limit,
    /// Where the bridges are written down
    #[arg(long, value_name = "DIR", default_value = "/var/lib/bifrostd")]
    state: PathBuf,
    /// Where the proxy's config, socket and log go
    #[arg(long, value_name = "DIR", default_value = "/run/bifrostd")]
    runtime: PathBuf,
    /// The upstreamer to run
    #[arg(long, value_name = "PROGRAM", default_value = "upstreamer")]
    upstreamer: PathBuf,
    /// tailscaled's LocalAPI socket, asked who a caller is
    #[arg(long, value_name = "PATH", default_value = whois::SOCKET)]
    tailscale_socket: PathBuf,
}

fn limit(text: &str) -> Result<Limit, String> {
    match span::parse(text)? {
        0 => Err("bridges need some time to be open".to_owned()),
        seconds => Ok(Limit(seconds)),
    }
}

/// Prints a line to stdout. Whoever closed the pipe has what they wanted.
fn print(line: &str) {
    let _ = writeln!(io::stdout(), "{line}");
}

/// Prints a line for the person at the terminal, who may have closed it.
fn say(line: &str) {
    let _ = writeln!(io::stderr(), "{line}");
}

/// Runs the command this process was started as.
pub fn main() -> ExitCode {
    let done = match Cli::parse().command {
        Command::Open(asked) => open(asked),
        Command::Ls { all } => list(all),
        Command::Extend { name, seconds } => extend(&name, seconds),
        Command::Close { names } => close(&names),
        Command::Logs { name } => logs(&name),
        Command::Doctor => return doctor::run(print),
        Command::Serve(told) => serve(told),
        Command::Completions { shell } => {
            clap_complete::generate(shell, &mut Cli::command(), "bifrost", &mut io::stdout());
            Ok(())
        }
        Command::Relay { keeper: _ } => relay::run(),
        Command::Watcher { grace } => program::watch(Duration::from_millis(grace)),
    };
    match done {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            say(&format!("bifrost: {error}"));
            ExitCode::FAILURE
        }
    }
}

fn said(failure: Failure) -> String {
    failure.to_string()
}

fn client() -> Result<Client, String> {
    Ok(Client::new(Config::find()?.keeper))
}

/// The place that `text` names: a port if it is a number, and a path otherwise.
fn place(text: &str) -> Result<Place, String> {
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return Files::find(text).map(Place::Files);
    }
    match text.parse() {
        Ok(port @ 1..) => Ok(Place::Port(port)),
        _ => Err(format!(
            "{text} is no port, they go from 1 to 65535. a folder of that name is ./{text}"
        )),
    }
}

/// What runs the service on `place`, if there are `words` for it.
fn program(words: Vec<String>, place: &Place) -> Result<Option<Program>, String> {
    if words.is_empty() {
        return Ok(None);
    }
    if let Place::Files(files) = place {
        return Err(format!(
            "bifrost serves {files} by itself. leave out the command, or name the port that it \
             listens on"
        ));
    }
    let directory = std::env::current_dir()
        .map_err(|error| format!("cannot tell which folder this is: {error}"))?;
    Ok(Some(Program { words, directory }))
}

fn open(asked: Open) -> Result<(), String> {
    let place = place(&asked.place)?;
    let program = program(asked.command, &place)?;
    if let Place::Files(files) = &place
        && !files.has_front_page()
    {
        say(
            "the folder has no index.html, so the address itself answers 404. its files answer at \
             their own paths",
        );
    }
    let host = match asked.host_header {
        HostChoice::Auto => None,
        HostChoice::Public => Some(HostHeader::Public),
        HostChoice::Local => Some(HostHeader::Local),
    };
    let config = Config::find()?;
    let only = api::Only {
        tailnet: asked.tailscale,
        lan: asked.lan,
        ranges: asked.only,
    };
    let order = Order {
        keeper: config.keeper.clone(),
        ports: config.ports,
        place,
        name: asked.name,
        seconds: asked.seconds,
        password: asked.password,
        host,
        only: (only != api::Only::default()).then_some(only),
        program,
    };
    let client = Client::new(config.keeper);
    match asked.wait {
        true => wait(order, &client),
        false => {
            announce(&relay::detach(&order)?, order.host.is_some(), &client);
            Ok(())
        }
    }
}

/// Prints the address on stdout, and all there is to know about it on stderr. `chosen` says that
/// somebody chose the `Host`.
fn announce(opening: &Opening, chosen: bool, client: &Client) {
    let opened = &opening.opened;
    let bridge = &opened.bridge;
    print(&bridge.url);
    if opening.host == HostHeader::Local && !chosen {
        say("the service only answers to localhost, so that's the Host it gets");
    }
    match &opened.password {
        Some(password) => {
            say(&format!("password {password}, shown only now"));
            let path = door::PATH;
            say(&format!("no typing: {}{path}/{password}", bridge.url));
        }
        None if bridge.protected => say("it asks for the password it was given before"),
        None => {}
    }
    if let Some(only) = &bridge.only {
        say(&format!("open to {only} and nobody else"));
        // the address on stdout is where tailnet devices look like strangers
        if only.tailnet
            && let Ok(about) = client.about()
            && let Some(zone) = about.tailnet_zone
        {
            let url = format!("https://{}.{zone}", bridge.name);
            if url != bridge.url {
                say(&format!("tailnet devices cross at {url}"));
            }
        }
    }
    let close = format!("`bifrost close {}` takes it down", bridge.name);
    say(&match bridge.until == NEVER {
        true => format!("open until {close}."),
        false => format!("open until {}. {close}.", clock(bridge.until)),
    });
    match &opening.service {
        Runs::Itself => {}
        Runs::Here(log) => say(&format!(
            "the service runs until then, and is started again if it ends. its output is in {}",
            log.display()
        )),
        Runs::Already => say("bifrost already runs the service, and leaves it as it is"),
    }
}

/// `at` in local time, like `mon 28 dec, 23:40`.
fn clock(at: Timestamp) -> String {
    let local = at.to_zoned_datetime(TimeZone::system());
    local
        .strftime("%a %-d %b, %H:%M")
        .to_string()
        .to_lowercase()
}

/// Holds the bridge in this process until it ends or the terminal does.
fn wait(order: Order, client: &Client) -> Result<(), String> {
    relay::keep_from_children();
    let chosen = order.host.is_some();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("the relay cannot run: {error}"))?;
    let held = runtime.block_on(async {
        let on = |kind| signal(kind).map_err(|error| format!("cannot take signals: {error}"));
        let mut interrupt = on(SignalKind::interrupt())?;
        let mut terminate = on(SignalKind::terminate())?;
        let mut hangup = on(SignalKind::hangup())?;
        let stopped = async {
            tokio::select! {
                _ = interrupt.recv() => {}
                _ = terminate.recv() => {}
                _ = hangup.recv() => {}
            }
        };
        tokio::pin!(stopped);
        let prepared = tokio::select! {
            prepared = relay::prepare(order) => prepared?,
            () = &mut stopped => return Ok(None),
        };
        // a signal while the bridge opens closes it after
        let (opening, relay) = prepared.open().await?;
        announce(&opening, chosen, client);
        let ended = relay.hold(stopped).await;
        Ok::<_, String>(Some((opening.opened.bridge.name, ended)))
    });
    runtime.shutdown_background();
    let Some((name, ended)) = held? else {
        return Ok(());
    };
    match ended {
        Some(Ended::Closed) => say(&format!("{name} was closed")),
        Some(Ended::Over) => say(&format!("the time of {name} is over")),
        None => {
            client.close(&name).map_err(said)?;
            say(&format!("closed {name}"));
        }
    }
    Ok(())
}

fn list(all: bool) -> Result<(), String> {
    let api::Bridges { node, mut bridges } = client()?.bridges().map_err(said)?;
    if !all {
        bridges.retain(|bridge| bridge.node == node);
    }
    if bridges.is_empty() {
        say(&match all {
            true => "no bridges are open. `bifrost open 3000` opens one".to_owned(),
            false => {
                format!("{node} has no open bridges. `bifrost ls --all` lists every machine's")
            }
        });
        return Ok(());
    }
    for line in table(&bridges, all, Timestamp::now()) {
        print(&line);
    }
    Ok(())
}

/// `place` as a list has it: a port as its number, and a path from the home folder on.
fn short(place: &Place) -> String {
    match place {
        Place::Port(port) => port.to_string(),
        Place::Files(files) => {
            let home = std::env::var_os("HOME").unwrap_or_default();
            match files.path().strip_prefix(&home) {
                Ok(rest) if !home.is_empty() => format!("~/{}", rest.display()),
                _ => files.to_string(),
            }
        }
    }
}

/// The lines that list `bridges`, with a column for the machine if `machines`.
fn table(bridges: &[api::Bridge], machines: bool, now: Timestamp) -> Vec<String> {
    let row = |cells: [&str; 6]| cells.map(str::to_owned);
    let mut rows = vec![row(["NAME", "MACHINE", "TO", "LEFT", "WHO", "URL"])];
    rows.extend(bridges.iter().map(|bridge| {
        let left = match bridge.until == NEVER {
            true => span::EVER,
            false => u64::try_from(bridge.until.duration_since(now).as_secs()).unwrap_or(0),
        };
        let mut who = match &bridge.only {
            Some(only) => only.to_string(),
            None => "anyone".to_owned(),
        };
        if bridge.protected {
            who.push_str(", password");
        }
        let gone = match bridge.live {
            true => "",
            false => "  (its relay is gone)",
        };
        [
            bridge.name.to_string(),
            bridge.node.clone(),
            short(&bridge.place),
            span::left(left),
            who,
            format!("{}{gone}", bridge.url),
        ]
    }));
    let widths: Vec<usize> = (0..6)
        .map(|at| rows.iter().map(|row| row[at].len()).max().unwrap_or(0))
        .collect();
    let line = |row: &[String; 6]| {
        let mut line = String::new();
        for (at, cell) in row.iter().enumerate() {
            if at != 1 || machines {
                line.push_str(&format!("{cell:<width$}  ", width = widths[at]));
            }
        }
        line.trim_end().to_owned()
    };
    rows.iter().map(line).collect()
}

fn extend(name: &Name, seconds: Option<u64>) -> Result<(), String> {
    let bridge = client()?.extend(name, seconds).map_err(said)?;
    say(&match bridge.until == NEVER {
        true => format!("{name} is open until it's closed"),
        false => format!("{name} is open until {}", clock(bridge.until)),
    });
    Ok(())
}

fn close(names: &[Name]) -> Result<(), String> {
    let client = client()?;
    let mut open = client.bridges().map_err(said)?;
    let mut failures = Vec::new();
    for name in names {
        if let Err(failure) = client.close(name) {
            failures.push(failure.to_string());
            continue;
        }
        let at = open.bridges.iter().position(|bridge| bridge.name == *name);
        let closed = at.map(|at| open.bridges.swap_remove(at));
        // the port is free for the next one once this says so
        let port = closed
            .filter(|bridge| bridge.node == open.node)
            .filter(|bridge| open.leads_to(&bridge.place).next().is_none())
            .and_then(|bridge| match bridge.place {
                Place::Port(port) => Some(port),
                Place::Files(_) => None,
            });
        match port.is_none_or(Slot::becomes_free) {
            true => say(&format!("closed {name}")),
            false => failures.push(format!(
                "{name} is closed, and the service that bifrost ran for it still stops"
            )),
        }
    }
    match failures.is_empty() {
        true => Ok(()),
        false => Err(failures.join("\nbifrost: ")),
    }
}

fn logs(name: &Name) -> Result<(), String> {
    let mut stdout = io::stdout();
    for line in client()?.logs(name).map_err(said)? {
        let line = line.map_err(said)?;
        let crossing: api::Crossing = serde_json::from_str(&line)
            .map_err(|error| format!("the keeper sent a line that does not parse: {error}"))?;
        if writeln!(stdout, "{}", crossed(&crossing, &TimeZone::system())).is_err() {
            return Ok(());
        }
    }
    say(&format!("{name} is closed"));
    Ok(())
}

/// A request like `23:41:07  200  GET  /assets/index.js  12ms  203.0.113.9`.
fn crossed(crossing: &api::Crossing, zone: &TimeZone) -> String {
    let at = crossing.ts.to_zoned_datetime(zone.clone());
    let took = match crossing.duration {
        seconds if seconds < 1.0 => format!("{:.0}ms", seconds * 1000.0),
        seconds => format!("{seconds:.1}s"),
    };
    format!(
        "{}  {}  {}  {}  {took}  {}",
        at.strftime("%H:%M:%S"),
        crossing.status,
        // strangers choose what they ask for
        plain(&crossing.method),
        plain(&crossing.target),
        plain(&crossing.remote_ip),
    )
}

fn serve(told: Serve) -> Result<(), String> {
    let options = Options {
        zones: Zones {
            public: told.zone,
            tailnet: told.tailnet_zone,
        },
        listen: told.listen,
        // whoever reaches it says in X-Real-IP who the visitor is, so nothing past this machine may
        proxy: SocketAddr::from((Ipv4Addr::LOCALHOST, told.proxy_port)),
        limit: told.max,
        state: told.state,
        runtime: told.runtime,
        upstreamer: told.upstreamer,
        gate: Gate {
            socket: told.tailscale_socket,
            allow: told.allow,
        },
    };
    let runtime = tokio::runtime::Runtime::new()
        .map_err(|error| format!("the keeper cannot run: {error}"))?;
    let done = runtime.block_on(server::serve(options));
    runtime.shutdown_background();
    done
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_command_line_holds_together() {
        Cli::command().debug_assert();
    }

    fn bridge(name: &str, live: bool, only: Option<api::Only>) -> api::Bridge {
        api::Bridge {
            name: name.parse().unwrap(),
            url: format!("https://{name}.example.com"),
            node: "laptop".to_owned(),
            place: Place::Port(3000),
            opened: Timestamp::UNIX_EPOCH,
            until: Timestamp::from_second(21_120).unwrap(),
            live,
            protected: only.is_some(),
            only,
        }
    }

    #[test]
    fn a_list_says_who_may_cross_and_which_relay_is_gone() {
        let only = api::Only {
            tailnet: true,
            lan: true,
            ranges: vec!["203.0.113.0/24".parse().unwrap()],
        };
        let bridges = [bridge("one", true, None), bridge("two", false, Some(only))];
        let lines = table(&bridges, false, Timestamp::UNIX_EPOCH);
        assert_eq!(
            lines,
            [
                "NAME  TO    LEFT   WHO                                     URL",
                "one   3000  5h52m  anyone                                  https://one.example.com",
                "two   3000  5h52m  tailnet, lan, 203.0.113.0/24, password  https://two.example.com  \
                 (its relay is gone)",
            ]
        );
        let lines = table(&bridges, true, Timestamp::UNIX_EPOCH);
        assert!(lines[0].starts_with("NAME  MACHINE  TO"));
    }

    #[test]
    fn a_request_is_one_line_a_terminal_can_take() {
        let crossing = api::Crossing {
            ts: "2026-12-27T02:41:07.655Z".parse().unwrap(),
            host: "one.example.com".to_owned(),
            method: "GET".to_owned(),
            target: "/a\u{1b}[2J".to_owned(),
            status: 200,
            duration: 0.0121,
            remote_ip: "203.0.113.9".to_owned(),
        };
        let line = crossed(&crossing, &TimeZone::UTC);
        assert_eq!(line, "02:41:07  200  GET  /a\\u{1b}[2J  12ms  203.0.113.9");
    }
}
