//! A service that bifrost runs itself: started for a bridge, started again when it dies, and
//! stopped with everything it started when the bridge ends.
//!
//! The process that holds the [`Server`] has a watcher beside it, a second process that stops the
//! service when the first is killed and can't.

use std::convert::Infallible;
use std::fmt;
use std::fs::{self, DirBuilder, File, TryLockError};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::time::Duration;

use rustix::io::Errno;
use rustix::process::{
    Pid, Signal, WaitId, WaitIdOptions, kill_process_group, test_kill_process_group, waitid,
};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::net::TcpStream;
use tokio::net::unix::pipe::Receiver;
use tokio::signal::unix::{self, SignalKind, signal};
use tokio::time::{Instant, sleep, timeout};

use crate::service::LOOPBACK;

/// The hidden command the watcher runs as.
pub const WATCHER: &str = "watcher";

/// What the watcher says once signals leave it alone.
const READY: &str = "ready\n";

/// How long a service may take until its port answers.
const START: Duration = Duration::from_secs(60);
/// How long a service may take to stop before it is stopped by force.
const GRACE: Duration = Duration::from_secs(10);
/// How long a service may take to be gone after its bridge has ended: its relay hears of that with
/// its next beat, and then the service has its [`GRACE`].
pub const GOING: Duration = Duration::from_secs(20);
/// How long the kernel may take to end what was stopped by force.
const LAST: Duration = Duration::from_secs(1);
/// The pause before a service that ended starts again. It doubles with each end.
const PAUSE: Duration = Duration::from_secs(1);
const LONGEST_PAUSE: Duration = Duration::from_secs(60);
/// How long a service has to run for the pause to be short again.
const SETTLED: Duration = Duration::from_secs(60);

/// How long a connection to loopback may take.
const CONNECT: Duration = Duration::from_secs(2);
/// How often a service that starts is asked whether it answers.
const ASK: Duration = Duration::from_millis(50);
/// How often a group that stops is looked at.
const LOOK: Duration = Duration::from_millis(20);

/// How long the log may grow, and how often that is checked.
const LOG_BYTES: u64 = 16 * 1024 * 1024;
const LOG_CHECK: Duration = Duration::from_secs(10);
/// How much of the end of the log an error may repeat.
const LAST_BYTES: u64 = 16 * 1024;
const LAST_LINES: usize = 20;

/// A command line to run a service with, and where.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Program {
    /// The program and its arguments, so never empty.
    pub words: Vec<String>,
    pub directory: PathBuf,
}

impl fmt::Display for Program {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&plain(&self.words.join(" ")))
    }
}

/// `text` with nothing in it that a terminal obeys.
pub(crate) fn plain(text: &str) -> String {
    text.chars()
        .map(|letter| match letter.is_control() {
            true => letter.escape_default().to_string(),
            false => letter.to_string(),
        })
        .collect()
}

/// The right to run the service on a port of this machine. One process has it at a time.
///
/// It is a lock on a file, which the watcher shares, so that a port is only free once the service is
/// gone from it.
pub struct Slot {
    port: u16,
    lock: File,
    /// Takes the service's output. Somebody may delete it, so it is opened anew by whoever writes.
    log: PathBuf,
}

impl Slot {
    /// Nothing when another relay runs a service there.
    pub fn take(port: u16) -> Result<Option<Self>, String> {
        let log = Self::log_of(port)?;
        let cannot = |error: io::Error| format!("cannot write to {}: {error}", log.display());
        if let Some(directory) = log.parent() {
            DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(directory)
                .map_err(cannot)?;
        }
        let lock = append(&lock_of(&log)).map_err(cannot)?;
        // whoever asks whether the port is free has the lock for a moment
        for _ in 0..5 {
            match lock.try_lock() {
                Ok(()) => {
                    append(&log)
                        .and_then(|log| log.set_len(0))
                        .map_err(cannot)?;
                    return Ok(Some(Self { port, lock, log }));
                }
                Err(TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(10)),
                Err(TryLockError::Error(error)) => return Err(cannot(error)),
            }
        }
        Ok(None)
    }

    /// Whether nobody runs a service on `port`. Creates nothing.
    pub fn is_free(port: u16) -> bool {
        let lock = Self::log_of(port)
            .ok()
            .and_then(|log| File::open(lock_of(&log)).ok());
        // shared, so that two who ask at once don't take each other for a relay
        lock.is_none_or(|lock| !matches!(lock.try_lock_shared(), Err(TryLockError::WouldBlock)))
    }

    /// Waits until nobody runs a service on `port`, as long as one may take to go. Says whether it
    /// did.
    pub fn becomes_free(port: u16) -> bool {
        let start = Instant::now();
        while !Self::is_free(port) {
            if start.elapsed() > GOING {
                return false;
            }
            std::thread::sleep(LOOK);
        }
        true
    }

    /// The file for the service on `port`, in the folder XDG names for what outlives a restart.
    pub fn log_of(port: u16) -> Result<PathBuf, String> {
        let folder = |variable| {
            let folder = std::env::var_os(variable).map(PathBuf::from);
            folder.filter(|folder| folder.is_absolute())
        };
        let state = folder("XDG_STATE_HOME")
            .or_else(|| Some(folder("HOME")?.join(".local/state")))
            .ok_or("there is no folder for the service's log. set HOME or XDG_STATE_HOME to one")?;
        Ok(state.join(format!("bifrost/{port}.log")))
    }

    /// Where the service's output goes.
    pub fn log(&self) -> &Path {
        &self.log
    }

    /// Adds a line of bifrost's own to the log.
    fn note(&self, line: &str) {
        let line = format!("bifrost: {line}\n");
        let _ = append(&self.log).and_then(|mut log| log.write_all(line.as_bytes()));
    }

    /// The last lines of the log, each on a line of its own that a terminal can take.
    fn last_lines(&self) -> io::Result<String> {
        let mut log = File::open(&self.log)?;
        let start = log.metadata()?.len().saturating_sub(LAST_BYTES);
        log.seek(SeekFrom::Start(start))?;
        let mut end = Vec::new();
        log.take(LAST_BYTES).read_to_end(&mut end)?;
        let end = String::from_utf8_lossy(&end);
        let lines: Vec<&str> = end.trim_end().lines().collect();
        let lines = &lines[lines.len().saturating_sub(LAST_LINES)..];
        Ok(lines
            .iter()
            .map(|line| format!("\n{}", plain(line)))
            .collect())
    }
}

fn append(path: &Path) -> io::Result<File> {
    let mut options = File::options();
    options.create(true).append(true).mode(0o600).open(path)
}

/// The file whose lock is the slot that has its log at `log`.
fn lock_of(log: &Path) -> PathBuf {
    log.with_extension("lock")
}

/// Empties `log` when it has grown past `limit`. Whoever appends goes on at the start.
fn trim(log: &Path, limit: u64) {
    if fs::metadata(log).is_ok_and(|log| log.len() > limit) {
        let _ = append(log).and_then(|log| log.set_len(0));
    }
}

/// How a service is looked after.
#[derive(Clone, Debug)]
pub struct Care {
    /// The bifrost that has the [`WATCHER`] command.
    pub bifrost: PathBuf,
    /// How long the service may take until its port answers.
    pub start: Duration,
    /// How long it may take to stop before it is stopped by force.
    pub grace: Duration,
}

impl Care {
    /// The care of the bifrost that runs now.
    pub fn new() -> Result<Self, String> {
        let bifrost = std::env::current_exe()
            .map_err(|error| format!("cannot find the program of bifrost itself: {error}"))?;
        Ok(Self {
            bifrost,
            start: START,
            grace: GRACE,
        })
    }
}

/// A service that runs, with everything it started.
///
/// Dropped without a [`stop`](Self::stop), it is stopped by its watcher, and nobody waits for that.
pub struct Server {
    slot: Slot,
    program: Program,
    care: Care,
    watcher: Watcher,
    /// Nothing between an end and the next start.
    run: Option<Run>,
    /// The pause before the next start.
    pause: Duration,
    /// Says when a process this one started has ended.
    children: unix::Signal,
}

/// One run of the program.
struct Run {
    /// Leads its group. Until it is reaped, nobody else is given its id, which is the group's.
    leader: Child,
    group: Pid,
    since: Instant,
    /// Stays open and silent, as some programs end with their input.
    _stdin: Option<ChildStdin>,
}

impl Run {
    /// Whether the program ended. It isn't reaped by this.
    fn is_over(&self) -> bool {
        let options = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
        !matches!(waitid(WaitId::Pid(self.group), options), Ok(None))
    }
}

impl Server {
    /// Starts `program` and waits until its port answers.
    pub async fn start(slot: Slot, program: Program) -> Result<Self, String> {
        Self::start_with(slot, program, Care::new()?).await
    }

    /// Starts `program` with a `care` of its own.
    pub async fn start_with(slot: Slot, program: Program, care: Care) -> Result<Self, String> {
        let port = slot.port;
        if answers(port).await {
            return Err(format!(
                "something answers on port {port} already. stop it to have bifrost run \
                 `{program}`, or open the port without a command"
            ));
        }
        let mut server = Self::idle(slot, program, care).await?;
        match server.settle().await {
            Ok(()) => Ok(server),
            Err(error) => {
                server.stop().await;
                Err(error)
            }
        }
    }

    /// A server that starts `program` once it is [kept](Self::keep).
    pub async fn idle(slot: Slot, program: Program, care: Care) -> Result<Self, String> {
        let children = signal(SignalKind::child())
            .map_err(|error| format!("cannot learn when `{program}` ends: {error}"))?;
        Ok(Self {
            watcher: Watcher::start(&care, &slot).await?,
            slot,
            program,
            care,
            run: None,
            pause: PAUSE,
            children,
        })
    }

    /// Starts the program for the first time, and waits until its port answers.
    async fn settle(&mut self) -> Result<(), String> {
        self.launch().await?;
        let (port, patience) = (self.slot.port, self.care.start);
        let deadline = Instant::now() + patience;
        let why = loop {
            let answered = answers(port).await;
            if self.run.as_ref().is_none_or(Run::is_over) {
                let status = self.clear().await;
                break format!("`{}` {status} before port {port} answered", self.program);
            }
            if answered {
                return Ok(());
            }
            if Instant::now() > deadline {
                self.clear().await;
                break format!(
                    "`{}` ran for {} seconds, and port {port} did not answer",
                    self.program,
                    patience.as_secs()
                );
            }
            sleep(ASK).await;
        };
        let said = match self.slot.last_lines() {
            Ok(lines) if !lines.is_empty() => format!(". the last it said:{lines}"),
            _ => ". it said nothing".to_owned(),
        };
        Err(format!(
            "{why}. it has to stay in the foreground and listen on port {port}{said}"
        ))
    }

    /// Starts the program, with a watcher that knows of it.
    async fn launch(&mut self) -> Result<(), String> {
        if self.watcher.tell(None).is_err() {
            self.watcher.end();
            self.watcher = Watcher::start(&self.care, &self.slot).await?;
        }
        let directory = &self.program.directory;
        let [name, arguments @ ..] = self.program.words.as_slice() else {
            return Err("there is no command to run".to_owned());
        };
        let cannot = |error: io::Error| {
            format!(
                "cannot start {} in {}: {error}",
                plain(name),
                directory.display()
            )
        };
        let output = append(&self.slot.log).map_err(cannot)?;
        let mut leader = Command::new(name)
            .args(arguments)
            .current_dir(directory)
            .env("PORT", self.slot.port.to_string())
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(output.try_clone().map_err(cannot)?)
            .stderr(output)
            .spawn()
            .map_err(cannot)?;
        let group = Pid::from_child(&leader);
        let _ = self.watcher.tell(Some(group));
        self.run = Some(Run {
            _stdin: leader.stdin.take(),
            leader,
            group,
            since: Instant::now(),
        });
        Ok(())
    }

    /// Stops what there is of the run, and says how its program ended. When it is dropped before
    /// its end, the run is still there to be stopped.
    async fn clear(&mut self) -> String {
        let Some(run) = &mut self.run else {
            return "ended".to_owned();
        };
        let group = run.group;
        stop_group(group, self.care.grace).await;
        let deadline = Instant::now() + LAST;
        while !run.is_over() && Instant::now() < deadline {
            sleep(LOOK).await;
        }
        // in this order, and at once: with the leader reaped, its id may be given to somebody else
        let _ = self.watcher.tell(None);
        let status = run.leader.try_wait().ok().flatten();
        self.run = None;
        vanish(group).await;
        status.map_or_else(|| "ended".to_owned(), ended)
    }

    /// Starts it again whenever it ends. Never returns, and is safe to drop at any await point.
    pub async fn keep(&mut self) -> Infallible {
        let log = self.slot.log.clone();
        let trimmed = async {
            loop {
                sleep(LOG_CHECK).await;
                trim(&log, LOG_BYTES);
            }
        };
        tokio::select! {
            never = self.revive() => never,
            never = trimmed => never,
        }
    }

    async fn revive(&mut self) -> Infallible {
        loop {
            if let Some(run) = &self.run {
                while !run.is_over() {
                    if self.watcher.is_over()
                        && let Ok(watcher) = Watcher::start(&self.care, &self.slot).await
                    {
                        self.watcher = watcher;
                        let _ = self.watcher.tell(Some(run.group));
                    }
                    self.children.recv().await;
                }
                if run.since.elapsed() >= SETTLED {
                    self.pause = PAUSE;
                }
                let status = self.clear().await;
                self.postpone(&format!("{} {status}. starting it again", self.program));
            }
            sleep(self.pause).await;
            self.pause = (self.pause * 2).min(LONGEST_PAUSE);
            if answers(self.slot.port).await {
                self.postpone(&format!(
                    "something else answers on port {}. looking again",
                    self.slot.port
                ));
            } else if let Err(error) = self.launch().await {
                self.postpone(&format!("{error}. trying again"));
            }
        }
    }

    /// Notes what is to come after the pause.
    fn postpone(&self, what: &str) {
        self.slot
            .note(&format!("{what} in {}s", self.pause.as_secs()));
    }

    /// Stops it and everything it started. The slot is free after.
    pub async fn stop(mut self) {
        self.clear().await;
        self.watcher.end();
        // closing the file isn't enough at once: on macos a program that couldn't be started has a
        // copy of it for another moment
        let _ = self.slot.lock.unlock();
    }

    /// Where its output goes.
    pub fn log(&self) -> &Path {
        self.slot.log()
    }
}

/// How a program ended, like `ended with exit status 1` or `ended with signal 9 (SIGKILL)`.
fn ended(status: ExitStatus) -> String {
    format!("ended with {}", status.to_string().replacen(": ", " ", 1))
}

/// Whether anything answers on `port`, on either loopback address.
async fn answers(port: u16) -> bool {
    for ip in LOOPBACK {
        if let Ok(Ok(stream)) = timeout(CONNECT, TcpStream::connect((ip, port))).await
            // a port of the range connections are made from can end up connected to itself
            && stream.local_addr().ok() != stream.peer_addr().ok()
        {
            return true;
        }
    }
    false
}

/// Asks a process group to stop, and stops it by force after `grace`.
async fn stop_group(group: Pid, grace: Duration) {
    for (signal, patience) in [(Signal::TERM, grace), (Signal::KILL, LAST)] {
        let _ = kill_process_group(group, signal);
        let deadline = Instant::now() + patience;
        while !is_gone(group).await {
            if Instant::now() > deadline {
                break;
            }
            sleep(LOOK).await;
        }
    }
}

/// Waits until a stopped group, whose leader is reaped, has let go of its port. On macos a process
/// already counts as gone while the kernel closes what it had open.
async fn vanish(group: Pid) {
    let deadline = Instant::now() + LAST;
    while cfg!(target_os = "macos")
        && test_kill_process_group(group) != Err(Errno::SRCH)
        && Instant::now() < deadline
    {
        sleep(LOOK).await;
    }
}

/// Whether nothing of a process group runs. What ended and isn't reaped doesn't count.
async fn is_gone(group: Pid) -> bool {
    // away from the runtime's thread, as a machine may have many processes to look through
    let looked = tokio::task::spawn_blocking(move || {
        // on macos it is an error too when all of the group waits to be reaped
        test_kill_process_group(group).is_err()
            || cfg!(target_os = "linux") && all_ended(group).unwrap_or(false)
    });
    looked.await.unwrap_or(false)
}

/// Whether every process of a group waits to be reaped, by what Linux tells of them.
fn all_ended(group: Pid) -> io::Result<bool> {
    let group = group.as_raw_nonzero().to_string();
    for process in fs::read_dir("/proc")? {
        let Ok(stat) = fs::read(process?.path().join("stat")) else {
            continue;
        };
        // `<pid> (<name>) <state> <parent> <group> ..`, and the name may have any letter in it
        let stat = String::from_utf8_lossy(&stat);
        let mut fields = stat
            .rsplit_once(") ")
            .map_or("", |(_, fields)| fields)
            .split(' ');
        let state = fields.next();
        if fields.nth(1) == Some(&group) && state != Some("Z") {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The process that stops the service if this one is killed.
struct Watcher {
    process: Child,
    /// Closes with this process, however it ends.
    ear: Option<ChildStdin>,
}

impl Watcher {
    /// Starts it, and waits until no polite signal ends it.
    async fn start(care: &Care, slot: &Slot) -> Result<Self, String> {
        let cannot = |error: io::Error| format!("cannot start the service's watcher: {error}");
        let mut process = Command::new(&care.bifrost)
            .arg(WATCHER)
            .arg(care.grace.as_millis().to_string())
            .current_dir("/")
            // a signal for the group of this process is not for the watcher
            .process_group(0)
            .stdin(Stdio::piped())
            // nothing is written there, but the lock on the slot lasts as long as it is open
            .stdout(slot.lock.try_clone().map_err(cannot)?)
            .stderr(Stdio::piped())
            .spawn()
            .map_err(cannot)?;
        let ready = process.stderr.take();
        let mut watcher = Self {
            ear: process.stdin.take(),
            process,
        };
        if let Some(ready) = ready {
            let ready = Receiver::from_owned_fd(ready.into()).map_err(cannot)?;
            let mut said = String::new();
            let _ = BufReader::new(ready).read_line(&mut said).await;
            if said != READY {
                watcher.end();
                return Err(format!(
                    "the service's watcher ended as it started: {}",
                    plain(said.trim_end())
                ));
            }
        }
        Ok(watcher)
    }

    /// Whether somebody ended it.
    fn is_over(&mut self) -> bool {
        !matches!(self.process.try_wait(), Ok(None))
    }

    /// Tells it which group runs now, or that none does.
    fn tell(&mut self, group: Option<Pid>) -> io::Result<()> {
        let line = format!("{}\n", Pid::as_raw(group));
        match &mut self.ear {
            Some(ear) => ear.write_all(line.as_bytes()),
            None => Err(io::ErrorKind::BrokenPipe.into()),
        }
    }

    /// Ends it once no group runs. It has nothing left to do then, and ignores a polite signal.
    fn end(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

/// Runs as the watcher, until the process that started it ends. Stops the group it last heard of
/// then, which has `grace` for it.
pub fn watch(grace: Duration) -> Result<(), String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("the watcher cannot run: {error}"))?;
    runtime.block_on(async {
        // with a handler they no longer end this process, which `pkill bifrost` would
        for kind in [
            SignalKind::terminate(),
            SignalKind::interrupt(),
            SignalKind::hangup(),
        ] {
            let _ = signal(kind);
        }
        let _ = io::stderr().write_all(READY.as_bytes());
        let mut group = None;
        // it may block, as nothing else runs here
        for line in io::stdin().lines().map_while(Result::ok) {
            // to signal group 1 is to signal every process there is
            let id = line.parse().ok().filter(|id| *id > 1);
            group = id.and_then(Pid::from_raw);
        }
        if let Some(group) = group {
            stop_group(group, grace).await;
            vanish(group).await;
        }
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_log_is_emptied_and_goes_on_at_its_start() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("3000.log");
        let mut service = append(&path).unwrap();
        service.write_all(b"12345678").unwrap();
        trim(&path, 8);
        assert_eq!(fs::read(&path).unwrap(), b"12345678");
        trim(&path, 7);
        service.write_all(b"9").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"9");
    }
}
