//! A blocking client of the keeper's api.

use std::fmt;
use std::io::{BufRead, BufReader};
use std::time::Duration;

use jiff::Timestamp;
use serde::Serialize;
use serde::de::DeserializeOwned;
use ureq::http::{Response, StatusCode};
use ureq::{Agent, Body};

use crate::api;
use crate::ledger::Place;
use crate::name::Name;

/// How long the keeper's machine may take to accept a connection. A tailnet path that has to be
/// found first takes a second or two.
pub const CONNECT: Duration = Duration::from_secs(4);
/// More than the keeper gives its proxy to take a change.
const TIMEOUT: Duration = Duration::from_secs(30);
/// A beat that takes longer is lost, and the next one is due.
const BEAT_TIMEOUT: Duration = Duration::from_secs(5);

/// Why the keeper did not do it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Failure {
    /// It answered no, and why.
    Refused { status: u16, error: String },
    /// It did not answer.
    Unreachable { keeper: String, error: String },
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused { error, .. } => f.write_str(error),
            Self::Unreachable { keeper, error } => write!(
                f,
                "the keeper at {keeper} doesn't answer: {error}. check that it runs and that \
                 this machine is on its tailnet"
            ),
        }
    }
}

#[derive(Clone)]
pub struct Client {
    agent: Agent,
    keeper: String,
}

impl Client {
    /// A client of the keeper at `keeper`, like `http://oracle:45733`.
    pub fn new(keeper: impl fmt::Display) -> Self {
        let agent = Agent::config_builder()
            .http_status_as_error(false)
            .max_redirects(0)
            // the keeper is on the tailnet, where the proxy of the environment leads nowhere
            .proxy(None)
            .timeout_connect(Some(CONNECT))
            .timeout_global(Some(TIMEOUT))
            .user_agent(concat!("bifrost/", env!("CARGO_PKG_VERSION")))
            .build()
            .new_agent();
        Self {
            agent,
            keeper: keeper.to_string(),
        }
    }

    pub fn about(&self) -> Result<api::About, Failure> {
        self.read(self.agent.get(self.at("/api/about")).call())
    }

    pub fn open(&self, order: &api::Open) -> Result<api::Opened, Failure> {
        self.post("/api/bridges", order)
    }

    pub fn bridges(&self) -> Result<api::Bridges, Failure> {
        self.read(self.agent.get(self.at("/api/bridges")).call())
    }

    /// Until when the caller's relay serves `name`, or nothing when it is to stop.
    pub fn beat(&self, name: &Name, relay: u16) -> Result<Option<Timestamp>, Failure> {
        let request = self
            .agent
            .post(self.at(&format!("/api/bridges/{name}/beat")))
            .config()
            .timeout_global(Some(BEAT_TIMEOUT))
            .build();
        match self.read::<api::Lease>(request.send_json(api::Relay { relay })) {
            Ok(lease) => Ok(Some(lease.until)),
            Err(Failure::Refused { status, .. }) if status == StatusCode::GONE => Ok(None),
            Err(failure) => Err(failure),
        }
    }

    /// Until when a bridge of the caller leads to `place`, or nothing when none does. With a `name`,
    /// it is about that bridge alone.
    pub fn until(&self, place: &Place, name: Option<&Name>) -> Result<Option<Timestamp>, Failure> {
        Ok(self
            .bridges()?
            .leads_to(place)
            .filter(|bridge| name.is_none_or(|name| *name == bridge.name))
            .map(|bridge| bridge.until)
            .max())
    }

    pub fn extend(&self, name: &Name, seconds: Option<u64>) -> Result<api::Bridge, Failure> {
        let path = format!("/api/bridges/{name}/extend");
        let extended: api::Extended = self.post(&path, &api::Extend { seconds })?;
        Ok(extended.bridge)
    }

    pub fn close(&self, name: &Name) -> Result<(), Failure> {
        let request = self.agent.delete(self.at(&format!("/api/bridges/{name}")));
        self.accepted(request.call()).map(drop)
    }

    /// Whether the keeper reaches `relay` on this machine.
    pub fn dial(&self, relay: u16) -> Result<(), Failure> {
        let request = self.agent.post(self.at("/api/dial"));
        self.accepted(request.send_json(api::Relay { relay }))
            .map(drop)
    }

    /// The access log lines of `name` from now on, until it closes. A keeper that goes away ends
    /// them with an error.
    pub fn logs(
        &self,
        name: &Name,
    ) -> Result<impl Iterator<Item = Result<String, Failure>> + use<>, Failure> {
        let request = self
            .agent
            .get(self.at(&format!("/api/bridges/{name}/logs")))
            .config()
            .timeout_global(None)
            .build();
        let response = self.accepted(request.call())?;
        let lines = BufReader::new(response.into_body().into_reader()).lines();
        let keeper = self.keeper.clone();
        Ok(lines.map(move |line| {
            line.map_err(|error| Failure::Unreachable {
                keeper: keeper.clone(),
                error: error.to_string(),
            })
        }))
    }

    fn at(&self, path: &str) -> String {
        format!("{}{path}", self.keeper)
    }

    fn post<T: DeserializeOwned>(&self, path: &str, body: &impl Serialize) -> Result<T, Failure> {
        self.read(self.agent.post(self.at(path)).send_json(body))
    }

    fn read<T: DeserializeOwned>(
        &self,
        result: Result<Response<Body>, ureq::Error>,
    ) -> Result<T, Failure> {
        let mut response = self.accepted(result)?;
        response
            .body_mut()
            .read_json()
            .map_err(|error| self.lost(&error))
    }

    /// The response, if it says yes.
    fn accepted(
        &self,
        result: Result<Response<Body>, ureq::Error>,
    ) -> Result<Response<Body>, Failure> {
        let mut response = result.map_err(|error| self.lost(&error))?;
        let status = response.status();
        if status.is_success() {
            return Ok(response);
        }
        let refusal = response.body_mut().read_json::<api::Refusal>();
        Err(Failure::Refused {
            status: status.as_u16(),
            error: match refusal {
                Ok(refusal) => refusal.error,
                Err(_) => format!("{} answered {status}, which no keeper does", self.keeper),
            },
        })
    }

    fn lost(&self, error: &ureq::Error) -> Failure {
        Failure::Unreachable {
            keeper: self.keeper.clone(),
            error: error.to_string(),
        }
    }
}
