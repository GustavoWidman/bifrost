//! What the keeper and its clients say to each other, as JSON.

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::ledger::{HostHeader, Place};
use crate::name::Name;
use crate::range::Range;

/// Whom a bridge lets cross. Each part lets somebody in.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Only {
    /// The devices of the tailnet.
    pub tailnet: bool,
    /// The devices behind the same router as the machine.
    pub lan: bool,
    pub ranges: Vec<Range>,
}

/// A bridge as clients see it, with nothing of its password but that there is one.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Bridge {
    pub name: Name,
    pub url: String,
    pub node: String,
    #[serde(flatten)]
    pub place: Place,
    pub opened: Timestamp,
    /// When it closes by itself, or [`NEVER`](crate::ledger::NEVER).
    pub until: Timestamp,
    /// Whether its relay was heard of lately.
    pub live: bool,
    pub protected: bool,
    /// Who may cross, or nothing for everyone.
    pub only: Option<Only>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct About {
    pub version: String,
    pub zone: String,
    /// The zone whose names lead tailnet devices to the proxy by the tailnet.
    pub tailnet_zone: Option<String>,
    /// The caller, by its tailnet name.
    pub node: String,
    pub max_seconds: u64,
}

/// A field nobody knows is refused, as it may be the one that keeps someone out.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Open {
    #[serde(flatten)]
    pub place: Place,
    /// The port the caller's relay listens on.
    pub relay: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<Name>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seconds: Option<u64>,
    pub password: bool,
    pub host: HostHeader,
    /// Who may cross from here on. Without it the bridge keeps the rule it has, and a new one is
    /// for everyone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub only: Option<Only>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Opened {
    pub bridge: Bridge,
    /// Told this once: the keeper has only its hash.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
    /// The bridge keeps the relay it had, and has no use for the caller's.
    pub kept_relay: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Bridges {
    /// The caller, by its tailnet name.
    pub node: String,
    pub bridges: Vec<Bridge>,
}

impl Bridges {
    /// The bridges of the caller that lead to `place`.
    pub fn leads_to(&self, place: &Place) -> impl Iterator<Item = &Bridge> {
        self.bridges
            .iter()
            .filter(move |bridge| bridge.node == self.node && bridge.place == *place)
    }
}

/// A relay of the caller, by its port.
#[derive(Debug, Serialize, Deserialize)]
pub struct Relay {
    pub relay: u16,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Lease {
    pub until: Timestamp,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Extend {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seconds: Option<u64>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Extended {
    pub bridge: Bridge,
}

/// Why not, as a sentence for the person at the terminal.
#[derive(Debug, Serialize, Deserialize)]
pub struct Refusal {
    pub error: String,
}

/// The fields of a line of the proxy's access log that clients show.
#[derive(Debug, Deserialize)]
pub struct Crossing {
    pub ts: Timestamp,
    pub host: String,
    pub method: String,
    pub target: String,
    pub status: u16,
    /// In seconds.
    pub duration: f64,
    pub remote_ip: String,
}
