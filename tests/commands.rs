//! Bridges whose service bifrost runs itself, with a real keeper, proxy, relay and command.
//!
//! The service is this test binary again, in the role of one.

// shared with the tests of bridges, which use all of it
#[allow(dead_code)]
mod common;

use std::net::{TcpListener, TcpStream};
use std::process::{Command, Stdio};
use std::time::Duration;

use common::{Kind, Said, Service, World, processes, signal, within};
use rustix::process::Signal;

const ROLE: &str = "BIFROST_TEST_SERVICE";
/// How long a service of these tests is there at most, whatever becomes of the test.
const LIFE: Duration = Duration::from_secs(60);

/// What this binary does as a service.
#[test]
#[ignore = "a role the other tests start"]
fn role() {
    if std::env::var_os(ROLE).is_some() {
        let port = std::env::var("PORT").unwrap();
        Service::on(&format!("127.0.0.1:{port}"), Kind::Plain);
        std::thread::sleep(LIFE);
    }
}

/// A world, and a port for a service that bifrost runs.
struct Stage {
    world: World,
    port: u16,
}

impl Stage {
    fn new() -> Self {
        let world = World::start();
        // the last port of the world's own block, which its relays reach after all others
        let port = world.api.port() + 31;
        world.relay_ports(world.api.port() + 2, port - 1);
        let work = world.path("work");
        std::fs::create_dir(&work).unwrap();
        Self { world, port }
    }

    /// `bifrost open` with `args` and `script` as the service.
    fn opening(&self, args: &[&str], script: &str) -> Command {
        let port = self.port.to_string();
        let words = [&["open", &port], args, &["--", "sh", "-c", script]].concat();
        let mut command = self.world.command(&words);
        command
            .current_dir(self.world.path("work"))
            .env(ROLE, "")
            .env("SERVICE", std::env::current_exe().unwrap());
        command
    }

    fn open(&self, args: &[&str], script: &str) -> Said {
        Said::from(self.opening(args, script).output().unwrap())
    }

    /// The processes of the service, by the folder they are told of.
    fn services(&self) -> Vec<u32> {
        let mark = format!("--mark={}", self.port);
        let all = processes().into_iter();
        all.filter(|(_, line)| line.contains(&mark) && !line.contains(" relay "))
            .map(|(pid, _)| pid)
            .collect()
    }

    /// A script that is the service itself.
    fn script(&self) -> String {
        format!(
            "exec \"$SERVICE\" role --exact --ignored --skip --mark={}",
            self.port
        )
    }

    fn answers(&self) -> bool {
        TcpStream::connect(("127.0.0.1", self.port)).is_ok()
    }

    /// Whether the service is there for visitors of `host`.
    fn serves(&self, host: &str) -> bool {
        self.world.status_soon(host) == Some(200)
    }

    /// Whether the port can be listened on right away. A process that another test starts meanwhile
    /// may answer there for a moment, so nothing is opened on the port after this.
    fn is_free(&self) -> bool {
        TcpListener::bind(("127.0.0.1", self.port)).is_ok()
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        for pid in self.world.relays() {
            signal(pid, Signal::KILL);
        }
        let gone = within(15, || self.services().is_empty());
        if !std::thread::panicking() {
            assert!(gone, "a service was left behind");
        }
    }
}

#[test]
fn a_command_runs_as_long_as_its_bridge() {
    let stage = Stage::new();
    // two programs, as `npm run dev` may start
    let script = format!(
        "sleep 60 --mark={} 2>/dev/null & {}",
        stage.port,
        stage.script()
    );
    let said = stage.open(&["--name", "dev"], &script);
    assert!(said.ok, "{}", said.err);
    let log = stage
        .world
        .path(&format!("home/bifrost/{}.log", stage.port));
    assert!(said.err.contains(log.to_str().unwrap()), "{}", said.err);
    assert_eq!(stage.world.get(&said.host()).status, 200);

    let closed = stage.world.bifrost(&["close", "dev"]);
    assert!(closed.ok, "{}", closed.err);
    assert!(stage.is_free() && stage.services().is_empty());
    assert!(stage.world.relays().is_empty());
}

#[test]
fn a_service_that_dies_comes_back_behind_the_same_bridge() {
    let stage = Stage::new();
    let said = stage.open(&[], &stage.script());
    let host = said.host();
    let (relays, services) = (stage.world.relays(), stage.services());
    assert_eq!(services.len(), 1);
    // whoever looks for the service by its command line finds nothing else
    let mark = format!("--mark={}", stage.port);
    let marked = processes()
        .into_iter()
        .filter(|(_, line)| line.contains(&mark));
    assert_eq!(marked.map(|(pid, _)| pid).collect::<Vec<_>>(), services);
    signal(services[0], Signal::KILL);
    assert!(within(5, || !stage.answers()));
    assert_eq!(stage.world.get(&host).status, 502);
    assert!(within(10, || stage.world.get(&host).status == 200));
    assert_ne!(stage.services(), services);
    assert_eq!(stage.world.relays(), relays);
}

#[test]
fn a_service_goes_when_the_lease_is_over_or_its_relay_is_killed() {
    let stage = Stage::new();
    let said = stage.open(&["--for", "2s"], &stage.script());
    assert!(said.ok, "{}", said.err);
    assert!(within(8, || stage.world.relays().is_empty()));
    assert!(!stage.answers());

    let host = stage.open(&["--name", "dev"], &stage.script()).host();
    stage.world.kill_relays();
    assert!(within(5, || stage.services().is_empty()));
    assert_eq!(stage.world.bridges().len(), 1);
    // the same command brings the bridge back under its name
    let again = stage.open(&[], &stage.script());
    assert_eq!(again.host(), host);
    assert_eq!(stage.world.get(&host).status, 200);
}

#[test]
fn a_command_given_right_after_its_relay_was_killed_runs() {
    // the second one is still there when the command is given again, and answers until it is
    // stopped by force
    for first in ["", "trap '' TERM; "] {
        let stage = Stage::new();
        let script = format!("{first}{}", stage.script());
        let host = stage.open(&["--name", "dev"], &script).host();
        let services = stage.services();
        stage.world.kill_relays();
        let again = stage.open(&[], &stage.script());
        assert!(again.ok, "{}", again.err);
        assert!(within(15, || {
            let new = stage.services();
            !new.is_empty() && new != services && stage.serves(&host)
        }));
        assert!(stage.world.bifrost(&["close", "dev"]).ok);
        assert!(stage.is_free());
    }
}

#[test]
fn a_service_runs_until_no_bridge_leads_to_it() {
    let stage = Stage::new();
    let one = stage.open(&["--name", "one"], &stage.script());
    assert!(one.ok, "{}", one.err);
    let (owner, services) = (stage.world.relays(), stage.services());
    // with the command and without
    let two = stage.open(&["--name", "two"], &stage.script()).host();
    let three = stage.world.open(stage.port, &["--name", "three"]);
    assert!(stage.world.bifrost(&["close", "one"]).ok);
    std::thread::sleep(Duration::from_secs(6));
    assert_eq!(stage.services(), services);
    assert!(stage.serves(&two) && stage.serves(&three));

    // the second relay has the command as well, and goes on when the first can't
    signal(owner[0], Signal::KILL);
    assert!(within(15, || stage.services() != services && stage.serves(&two)));
    let closed = stage.world.bifrost(&["close", "two", "three"]);
    assert!(closed.ok, "{}", closed.err);
    assert!(stage.is_free());
    assert!(within(8, || stage.world.relays().is_empty()));
    assert!(stage.is_free());
}

#[test]
fn a_service_doesnt_follow_its_bridges_name_to_another_port() {
    let stage = Stage::new();
    let other = Service::start();
    // the bridge has a relay before the command, so that the second one only runs the service
    let mut before = Command::new(std::env::current_exe().unwrap())
        .args(["role", "--exact", "--ignored"])
        .env(ROLE, "")
        .env("PORT", stage.port.to_string())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    assert!(within(10, || stage.answers()));
    stage.world.open(stage.port, &["--name", "dev"]);
    before.kill().unwrap();
    before.wait().unwrap();
    assert!(stage.open(&[], &stage.script()).ok);

    // as another machine closes it, which waits for nothing
    let closed = stage.world.call("DELETE", "/api/bridges/dev", None);
    assert!(closed.unwrap().status < 300);
    stage.world.open(other.port, &["--name", "dev"]);
    assert!(within(8, || stage.is_free()));
}

#[test]
fn a_command_given_again_leaves_the_service_that_runs() {
    let stage = Stage::new();
    let host = stage.open(&["--for", "1h"], &stage.script()).host();
    let (relays, services) = (stage.world.relays(), stage.services());
    let port = stage.port.to_string();
    // its output may be thrown away, and doesn't decide whether it runs
    let log = format!("home/bifrost/{port}.log");
    std::fs::remove_file(stage.world.path(&log)).unwrap();
    for said in [
        stage.open(&[], &stage.script()),
        stage.world.bifrost(&["open", &port]),
    ] {
        assert!(said.ok, "{}", said.err);
        assert_eq!(said.host(), host);
        assert!(said.err.contains("already runs"), "{}", said.err);
    }
    assert!(within(5, || stage.world.relays() == relays));
    assert_eq!(stage.services(), services);
    assert!(stage.world.bifrost(&["ls"]).out.contains("47h"));
}

#[test]
fn a_bridge_that_was_there_before_its_command_ends_it_too() {
    let stage = Stage::new();
    // a service that is not bifrost's, and dies
    let mut other = Command::new(std::env::current_exe().unwrap())
        .args(["role", "--exact", "--ignored"])
        .env(ROLE, "")
        .env("PORT", stage.port.to_string())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    assert!(within(10, || stage.answers()));
    let taken = stage.open(&[], &stage.script());
    assert!(!taken.ok && taken.err.contains("already"), "{}", taken.err);
    let host = stage.world.open(stage.port, &["--name", "dev"]);
    let relays = stage.world.relays();
    other.kill().unwrap();
    other.wait().unwrap();

    let said = stage.open(&[], &stage.script());
    assert!(said.ok, "{}", said.err);
    assert_eq!(said.host(), host);
    assert_eq!(stage.world.get(&host).status, 200);
    assert!(
        relays
            .iter()
            .all(|relay| stage.world.relays().contains(relay))
    );
    assert!(stage.world.bifrost(&["close", "dev"]).ok);
    assert!(stage.is_free());
    assert!(within(8, || stage.world.relays().is_empty()));
}

#[test]
fn a_command_that_fails_opens_nothing_and_says_why() {
    let stage = Stage::new();
    let said = stage.open(&[], "echo cannot find module vite; exit 3");
    assert!(!said.ok && said.out.is_empty());
    for part in ["cannot find module vite", "exit status 3"] {
        assert!(said.err.contains(part), "{}", said.err);
    }
    std::fs::write(stage.world.path("work/index.html"), "").unwrap();
    let mut folder = stage.world.command(&["open", ".", "--", "sh"]);
    let folder = folder.current_dir(stage.world.path("work"));
    let said = Said::from(folder.output().unwrap());
    assert!(!said.ok && said.err.contains("by itself"), "{}", said.err);
    assert!(stage.world.bridges().is_empty());
    assert!(within(2, || stage.world.relays().is_empty()));

    // the name is only refused once the service runs, which then has to go
    let service = Service::start();
    stage.world.open(service.port, &["--name", "dev"]);
    let taken = stage.open(&["--name", "dev"], &stage.script());
    assert!(
        !taken.ok && taken.err.contains("pick another name"),
        "{}",
        taken.err
    );
    assert!(stage.is_free());
}

#[test]
fn a_command_nobody_waits_for_is_stopped_before_it_answers() {
    let stage = Stage::new();
    let script = format!("sleep 60; : --mark={}", stage.port);
    let mut opening = stage.opening(&[], &script);
    let mut opening = opening.stderr(Stdio::null()).spawn().unwrap();
    // the command that was typed has the mark on its own line as well
    let typed = opening.id();
    let runs = || stage.services().iter().any(|pid| *pid != typed);
    assert!(within(5, runs));
    opening.kill().unwrap();
    opening.wait().unwrap();
    assert!(within(5, || stage.services().is_empty()));
    assert!(within(2, || stage.world.relays().is_empty()));
    assert!(stage.world.bridges().is_empty());
}

#[test]
fn waiting_ends_the_service_with_the_bridge() {
    use std::io::{BufRead, BufReader};
    let stage = Stage::new();
    let mut waiting = stage.opening(&["--wait"], &stage.script());
    let mut waiting = waiting
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut url = String::new();
    BufReader::new(waiting.stdout.take().unwrap())
        .read_line(&mut url)
        .unwrap();
    let host = url.trim_end().strip_prefix("https://").unwrap();
    assert_eq!(stage.world.get(host).status, 200);
    signal(waiting.id(), Signal::TERM);
    assert!(waiting.wait().unwrap().success());
    assert!(stage.is_free());
    assert!(stage.world.bridges().is_empty());
}
