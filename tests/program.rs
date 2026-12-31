//! Services that bifrost runs itself, as real processes.
//!
//! Each test has a process of its own hold the server, as a relay does. That process and the
//! services are this test binary again, in one of its roles.

// shared with the tests of bridges, which use all of it
#[allow(dead_code)]
mod common;

use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, Ipv4Addr, TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use bifrost::program::{Care, Program, Server, Slot, WATCHER};
use common::{processes, signal, within};
use rustix::process::{Pid, Signal, kill_process_group, setsid, test_kill_process_group};
use tempfile::TempDir;

const ROLE: &str = "BIFROST_TEST_ROLE";
const ORDER: &str = "BIFROST_TEST_ORDER";
/// How long a service of these tests is there at most, whatever becomes of the test.
const LIFE: Duration = Duration::from_secs(60);

/// What this binary does when a test or a script starts it as another process.
#[test]
#[ignore = "a role the other tests start"]
fn role() {
    let variable = |name| std::env::var(name).unwrap_or_default();
    match variable(ROLE).as_str() {
        "listen" => {
            let address = format!("127.0.0.1:{}", variable("PORT"));
            let listener = TcpListener::bind(address).unwrap();
            std::thread::spawn(move || listener.incoming().for_each(drop));
            std::thread::sleep(LIFE);
        }
        "stray" => {
            setsid().unwrap();
            fs::write("stray.pid", std::process::id().to_string()).unwrap();
            std::thread::sleep(LIFE);
        }
        "ask" => tell(match Slot::is_free(variable(ORDER).parse().unwrap()) {
            true => "free",
            false => "taken",
        }),
        "hold" => hold(&variable(ORDER)),
        _ => {}
    }
}

/// Tells the test a line. The harness has stdout for itself.
fn tell(line: &str) {
    let _ = std::io::stderr().write_all(format!("{line}\n").as_bytes());
}

/// Holds a server until stdin closes.
fn hold(order: &str) {
    type Order = (u16, Program, u64, u64);
    let (port, program, start, grace): Order = serde_json::from_str(order).unwrap();
    let care = Care {
        bifrost: env!("CARGO_BIN_EXE_bifrost").into(),
        start: Duration::from_millis(start),
        grace: Duration::from_millis(grace),
    };
    let Some(slot) = Slot::take(port).unwrap() else {
        return tell("taken");
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let mut server = match Server::start_with(slot, program, care).await {
            Ok(server) => server,
            Err(error) => {
                // before the test hears of it, so that a lock that is still held is noticed
                let free = Slot::is_free(port);
                return tell(&serde_json::json!([error, free]).to_string());
            }
        };
        tell("started");
        let closed =
            tokio::task::spawn_blocking(|| std::io::stdin().read_to_end(&mut Vec::new()).unwrap());
        tokio::select! {
            never = server.keep() => match never {},
            _ = closed => {}
        }
        server.stop().await;
        tell(match Slot::is_free(port) {
            true => "stopped",
            false => "stopped, and the slot is taken",
        });
    });
}

/// A folder and a port for a server, and the scripts it may run.
struct World {
    port: u16,
    dir: TempDir,
    start: Duration,
    grace: Duration,
    _port: File,
}

impl World {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        for role in ["listen", "stray"] {
            let script = format!("{ROLE}={role} exec \"$BINARY\" role --exact --ignored\n");
            fs::write(dir.path().join(role), script).unwrap();
        }
        let (port, lock) = common::block();
        Self {
            port,
            dir,
            start: Duration::from_secs(20),
            grace: Duration::from_secs(10),
            _port: lock,
        }
    }

    fn role(&self, role: &str, order: &str) -> Command {
        let binary = std::env::current_exe().unwrap();
        let mut command = Command::new(&binary);
        command
            .args(["role", "--exact", "--ignored", "--nocapture"])
            .env(ROLE, role)
            .env(ORDER, order)
            .env("BINARY", binary)
            .env("XDG_STATE_HOME", self.dir.path().join("state"))
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        command
    }

    /// Has a process run `script` as the service.
    fn hold(&self, script: &str) -> Holder {
        let script = format!("echo $$ >> groups; {script}");
        self.hold_words(&["sh", "-c", &script])
    }

    fn hold_words(&self, words: &[&str]) -> Holder {
        let program = Program {
            words: words.iter().map(|word| (*word).to_owned()).collect(),
            directory: self.dir.path().to_owned(),
        };
        let times = (self.start.as_millis(), self.grace.as_millis());
        let order = serde_json::json!([self.port, program, times.0 as u64, times.1 as u64]);
        let mut command = self.role("hold", &order.to_string());
        let mut process = alone(|| command.stdin(Stdio::piped()).spawn().unwrap());
        let said = BufReader::new(process.stderr.take().unwrap());
        Holder { process, said }
    }

    /// A service that is there.
    fn started(&self, script: &str) -> Holder {
        let mut holder = self.hold(script);
        assert_eq!(holder.says(), "started");
        assert!(self.answers());
        holder
    }

    /// Why a server doesn't start.
    fn refused(&self, mut holder: Holder) -> String {
        let said = holder.says();
        let (error, free): (String, bool) = serde_json::from_str(&said).expect(&said);
        assert!(free, "the slot is taken");
        assert!(self.groups().iter().all(|group| !runs(*group)));
        error
    }

    /// The groups of each run so far.
    fn groups(&self) -> Vec<Pid> {
        let groups = fs::read_to_string(self.dir.path().join("groups")).unwrap_or_default();
        let ids = groups.lines().map(|line| line.parse().unwrap());
        ids.map(|id| Pid::from_raw(id).unwrap()).collect()
    }

    fn log_path(&self) -> PathBuf {
        let state = self.dir.path().join("state/bifrost");
        state.join(format!("{}.log", self.port))
    }

    fn log(&self) -> String {
        fs::read_to_string(self.log_path()).unwrap_or_default()
    }

    fn answers(&self) -> bool {
        alone(|| TcpStream::connect((Ipv4Addr::LOCALHOST, self.port)).is_ok())
    }

    /// Whether the slot is free, as another process sees it.
    fn is_free(&self) -> bool {
        let mut command = self.role("ask", &self.port.to_string());
        let output = alone(|| command.output().unwrap());
        match String::from_utf8_lossy(&output.stderr).trim() {
            "free" => true,
            "taken" => false,
            other => panic!("{other}"),
        }
    }
}

impl Drop for World {
    fn drop(&mut self) {
        for group in self.groups() {
            if std::thread::panicking() && runs(group) {
                let _ = kill_process_group(group, Signal::KILL);
            }
        }
        if std::thread::panicking() {
            eprintln!("the log:\n{}", self.log());
        }
    }
}

/// The process that holds a server.
struct Holder {
    process: Child,
    said: BufReader<std::process::ChildStderr>,
}

impl Holder {
    fn says(&mut self) -> String {
        let mut line = String::new();
        self.said.read_line(&mut line).unwrap();
        line.trim_end().to_owned()
    }

    /// Has it stop the server, and says how long that took.
    fn stop(&mut self) -> Duration {
        let start = Instant::now();
        drop(self.process.stdin.take());
        assert_eq!(self.says(), "stopped");
        start.elapsed()
    }
}

impl Drop for Holder {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

/// Runs `make`, which opens a socket or starts a process, while no other test does either. On macos
/// a process that starts would inherit what another thread is about to open.
fn alone<T>(make: impl FnOnce() -> T) -> T {
    static TURN: Mutex<()> = Mutex::new(());
    let _turn = TURN.lock().unwrap_or_else(PoisonError::into_inner);
    make()
}

/// Listens on `port` of `ip`, if nobody else does.
fn listen(ip: impl Into<IpAddr>, port: u16) -> Option<TcpListener> {
    alone(|| TcpListener::bind((ip.into(), port)).ok())
}

fn runs(group: Pid) -> bool {
    test_kill_process_group(group).is_ok()
}

#[test]
fn a_stop_leaves_nothing_of_a_script_with_two_programs() {
    let world = World::new();
    let mut holder = world.started("sleep 60 & sh listen");
    let group = world.groups()[0];
    assert!(runs(group));
    assert!(holder.stop() < Duration::from_secs(5));
    assert!(within(1, || !runs(group)));
    assert!(!world.answers());
}

#[test]
fn a_program_that_ignores_a_signal_is_stopped_by_force() {
    let mut world = World::new();
    world.grace = Duration::from_millis(500);
    // what a shell ignores, the programs it runs ignore too
    let mut holder = world.started("trap '' TERM; sh listen");
    let took = holder.stop();
    assert!(
        took >= world.grace && took < Duration::from_secs(5),
        "{took:?}"
    );
    assert!(within(1, || !runs(world.groups()[0])));
}

#[test]
fn a_command_that_ends_early_is_an_error_with_its_last_lines() {
    let world = World::new();
    let script = r#"for n in $(seq 100 130); do echo "line $n"; done
        sleep 60 &
        printf 'no \033[31mconfig\n' >&2; exit 3"#;
    let error = world.refused(world.hold(script));
    let (why, lines) = error.split_once(":\n").unwrap();
    let port = world.port;
    assert!(why.contains(&format!("ended with exit status 3 before port {port}")));
    assert!(why.contains(&format!("stay in the foreground and listen on port {port}")));
    let lines: Vec<&str> = lines.lines().collect();
    assert_eq!(lines.len(), 20);
    assert_eq!(lines[0], "line 112");
    assert_eq!(lines[19], r"no \u{1b}[31mconfig");
    assert_eq!(world.groups().len(), 1);
}

#[test]
fn a_command_that_never_listens_is_an_error() {
    let mut world = World::new();
    world.start = Duration::from_secs(2);
    let error = world.refused(world.hold("echo busy; sleep 60"));
    assert!(error.contains("did not answer"), "{error}");
    assert!(
        error.contains("listen on port") && error.ends_with("\nbusy"),
        "{error}"
    );
}

#[test]
fn a_program_that_is_not_there_is_an_error() {
    let world = World::new();
    let error = world.refused(world.hold_words(&["no-such-program", "dev"]));
    assert!(
        error.starts_with("cannot start no-such-program in "),
        "{error}"
    );
}

#[test]
fn a_port_taken_on_either_loopback_is_refused() {
    for ip in bifrost::service::LOOPBACK {
        let world = World::new();
        let _taken = listen(ip, world.port).unwrap();
        let error = world.refused(world.hold("sh listen"));
        assert!(error.contains("answers on port"), "{ip}: {error}");
        assert!(error.contains("stop it") && error.contains("without a command"));
        assert!(world.groups().is_empty());
    }
}

#[test]
fn a_server_that_dies_comes_back() {
    let world = World::new();
    let mut holder = world.started("sleep 60 & sh listen; exit 4");
    for (run, pause) in [(1, 1), (2, 2)] {
        let group = world.groups()[run - 1];
        // the program itself, and not what else it left in its group
        signal(group.as_raw_nonzero().get().cast_unsigned(), Signal::KILL);
        assert!(within(5, || !runs(group)));
        assert!(within(10, || world.groups().len() > run && world.answers()));
        let log = world.log();
        let ends: Vec<&str> = log
            .lines()
            .filter(|line| line.starts_with("bifrost: "))
            .collect();
        assert_eq!(ends.len(), run, "{log}");
        let end = format!("ended with signal 9 (SIGKILL). starting it again in {pause}s");
        assert!(ends[run - 1].contains("sh -c ") && ends[run - 1].ends_with(&end));
    }
    holder.stop();
    assert!(!world.answers());
}

#[test]
fn a_server_is_not_started_over_somebody_elses() {
    let world = World::new();
    let mut holder = world.started("sh listen");
    kill_process_group(world.groups()[0], Signal::KILL).unwrap();
    let mut other = None;
    assert!(within(1, || {
        other = listen(Ipv4Addr::LOCALHOST, world.port);
        other.is_some()
    }));
    let told = format!("something else answers on port {}", world.port);
    assert!(within(5, || world.log().contains(&told)));
    assert_eq!(world.groups().len(), 1);
    drop(other);
    assert!(within(10, || world.groups().len() == 2 && world.answers()));
    holder.stop();
}

#[test]
fn a_server_goes_with_the_process_that_holds_it() {
    let mut world = World::new();
    // tells this test's watcher from the others by its command line
    world.grace = Duration::from_millis(world.port.into());
    let mut holder = world.started("sleep 60 & sh listen");
    let line = format!(" {WATCHER} {}", world.port);
    let watchers = || {
        let all = alone(processes).into_iter();
        let ours = all.filter(|(_, command)| command.trim_end().ends_with(&line));
        ours.map(|(pid, _)| pid).collect::<Vec<_>>()
    };
    let watcher = watchers();
    assert_eq!(watcher.len(), 1);
    // as `pkill bifrost` does, and a terminal that closes
    for polite in [Signal::TERM, Signal::INT, Signal::HUP] {
        signal(watcher[0], polite);
    }
    assert!(!world.is_free());
    holder.process.kill().unwrap();
    holder.process.wait().unwrap();
    assert!(within(5, || !runs(world.groups()[0])));
    assert!(within(5, || world.is_free()));
    assert!(!world.answers());
    assert!(within(5, || watchers().is_empty()));
}

#[test]
fn a_watcher_that_is_killed_has_a_successor() {
    // alone, and with the service it watches
    for runs_before in [1, 2] {
        let mut world = World::new();
        world.grace = Duration::from_millis(world.port.into());
        let mut holder = world.started("sh listen");
        let line = format!(" {WATCHER} {}", world.port);
        let watchers = || -> Vec<u32> {
            let all = alone(processes).into_iter();
            all.filter(|(_, command)| command.trim_end().ends_with(&line))
                .map(|(pid, _)| pid)
                .collect()
        };
        let first = watchers();
        assert_eq!(first.len(), 1);
        signal(first[0], Signal::KILL);
        if runs_before == 2 {
            kill_process_group(world.groups()[0], Signal::KILL).unwrap();
        }
        assert!(within(10, || {
            let now = watchers();
            now.len() == 1 && now != first && world.groups().len() == runs_before && world.answers()
        }));
        // the new one is there a moment before it is told of the group
        std::thread::sleep(Duration::from_millis(500));
        holder.process.kill().unwrap();
        assert!(within(5, || !runs(world.groups()[runs_before - 1])));
    }
}

#[test]
fn a_slot_is_for_one_at_a_time() {
    let world = World::new();
    assert!(world.is_free());
    assert!(!world.dir.path().join("state").exists());
    let mut holder = world.started("sh listen");
    assert!(!world.is_free());
    let log = world.log();
    assert_eq!(world.hold("sh listen").says(), "taken");
    assert_eq!(world.log(), log);
    holder.stop();
    assert!(world.is_free());
    // and the next one has a log of its own
    fs::write(world.log_path(), "old").unwrap();
    let mut holder = world.started("sh listen");
    assert!(!world.log().contains("old"));
    holder.stop();
}

#[test]
fn a_program_that_left_the_group_does_not_keep_the_slot() {
    let world = World::new();
    let mut holder = world.started("sh stray & sh listen");
    let mut stray = None;
    assert!(within(5, || {
        let pid = fs::read_to_string(world.dir.path().join("stray.pid"));
        stray = pid.ok().and_then(|pid| pid.parse().ok());
        stray.is_some()
    }));
    holder.stop();
    let stray = Pid::from_raw(stray.unwrap()).unwrap();
    assert!(runs(stray));
    kill_process_group(stray, Signal::KILL).unwrap();
}

#[test]
fn a_program_has_its_port_its_folder_and_an_open_stdin() {
    let world = World::new();
    let script = r#"sh listen & echo "port $PORT"; ls; cat; echo "stdin closed""#;
    let mut holder = world.started(script);
    std::thread::sleep(Duration::from_millis(300));
    let log = world.log();
    assert!(log.contains(&format!("port {}\n", world.port)), "{log}");
    assert!(log.contains("\ngroups\n") && !log.contains("stdin closed"));
    let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&world.log_path()), 0o600);
    assert_eq!(mode(world.log_path().parent().unwrap()), 0o700);
    holder.stop();
}
