//! Which bridge leads where, and until when. No IO and no clock: the time is an argument.

use std::collections::BTreeMap;
use std::fmt;
use std::net::SocketAddr;

use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};

use crate::files::Files;
use crate::name::Name;
use crate::password::PasswordHash;
use crate::range::Range;
use crate::rule::Rule;
use crate::span;

/// How long a relay may stay silent before its bridge counts as down.
pub const SILENCE: SignedDuration = SignedDuration::from_secs(20);

/// A public name that leads to one place on one machine until a time.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bridge {
    pub name: Name,
    /// The machine that opened it, the first label of its tailnet name.
    pub node: String,
    #[serde(flatten)]
    pub place: Place,
    pub far_end: FarEnd,
    pub opened: Timestamp,
    /// When it closes by itself, or [`NEVER`].
    pub until: Timestamp,
    // both are asked for by name, as a file without one must not read as a bridge without it
    #[serde(deserialize_with = "Option::deserialize")]
    pub password: Option<PasswordHash>,
    pub host: HostHeader,
    /// Who may cross, or nothing for everyone.
    #[serde(deserialize_with = "Option::deserialize")]
    pub only: Option<Rule>,
}

/// What a bridge leads to on the machine that opened it. As JSON it is a field of the bridge,
/// `"port": 3000` or `"files": "/srv/site"`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Place {
    /// A service that listens there.
    Port(u16),
    /// Files that the relay serves itself.
    Files(Files),
}

impl fmt::Display for Place {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Port(port) => write!(f, "port {port}"),
            Self::Files(files) => files.fmt(f),
        }
    }
}

/// Where the proxy connects for a bridge.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FarEnd {
    Relay(SocketAddr),
    /// Another bridge's relay listens where this one's did.
    Gone,
}

/// The `Host` a service is asked with.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HostHeader {
    /// The bridge's own, as the browser sent it.
    Public,
    /// `localhost` and the service's port.
    Local,
}

/// The end of a bridge that stays open until somebody closes it. Every other end is before it, so
/// that whatever compares ends needs no case for this one.
pub const NEVER: Timestamp = Timestamp::MAX;

/// How long a bridge stays open when nobody says, in seconds.
pub const USUAL: u64 = 48 * 3600;

/// The longest a bridge stays open without being asked for again, in seconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limit(pub u64);

/// How long a bridge is to stay open, within the [`Limit`].
#[derive(Clone, Copy, Debug)]
pub enum Term {
    /// As long as was asked for.
    Asked(SignedDuration),
    /// As long as bridges do when nobody says.
    Usual(SignedDuration),
}

impl Limit {
    /// The term `seconds` asks for, or the usual one as far as the limit allows it.
    pub fn term(self, seconds: Option<u64>) -> Result<Term, Refused> {
        let length =
            |seconds| SignedDuration::from_secs(i64::try_from(seconds).unwrap_or(i64::MAX));
        match seconds {
            None => Ok(Term::Usual(length(USUAL.min(self.0)))),
            Some(0) => Err(Refused::NoTime),
            Some(seconds) if seconds > self.0 => Err(Refused::TooLong { limit: self }),
            Some(seconds) => Ok(Term::Asked(length(seconds))),
        }
    }
}

impl Term {
    /// The end of a lease that starts `now`, for a bridge that was to end at `before` if there was
    /// one. Only a time that somebody asks for ends a bridge earlier than that.
    fn until(self, now: Timestamp, before: Option<Timestamp>) -> Timestamp {
        let end = |length| now.checked_add(length).unwrap_or(NEVER);
        match self {
            Self::Usual(length) => before.map_or(end(length), |before| before.max(end(length))),
            Self::Asked(length) => end(length),
        }
    }
}

/// What a machine asks for when it opens a bridge.
#[derive(Clone, Debug)]
pub struct Ask {
    pub node: String,
    pub place: Place,
    /// The relay the machine started for it.
    pub relay: SocketAddr,
    pub name: Option<Name>,
    pub term: Term,
    /// A password to ask for from here on. Without one, the bridge keeps what it has.
    pub password: Option<PasswordHash>,
    pub host: HostHeader,
    /// Who may cross from here on. Without it, the bridge keeps the rule it has.
    pub only: Option<Rule>,
}

/// Why the ledger stays as it is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refused {
    Taken {
        name: Name,
        node: String,
        place: Place,
    },
    TooLong {
        limit: Limit,
    },
    NoTime,
    Unknown(Name),
}

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Taken { name, node, place } => write!(
                f,
                "{name} already leads to {place} of {node}. pick another name, or take that \
                 bridge down with `bifrost close {name}`"
            ),
            Self::TooLong { limit } => write!(
                f,
                "a bridge stays open for {} at most. ask for that or less, or raise the keeper's \
                 --max",
                span::exact(limit.0)
            ),
            Self::NoTime => f.write_str("a bridge can't be open for no time at all"),
            Self::Unknown(name) => write!(
                f,
                "no bridge is called {name}. `bifrost ls --all` lists the ones there are"
            ),
        }
    }
}

/// Every bridge there is.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "File", into = "File")]
pub struct Ledger(BTreeMap<Name, Bridge>);

/// The ledger as it is written down.
#[derive(Serialize, Deserialize)]
struct File {
    bridges: Vec<Bridge>,
}

impl TryFrom<File> for Ledger {
    type Error = String;

    fn try_from(file: File) -> Result<Self, String> {
        let mut bridges = BTreeMap::new();
        for bridge in file.bridges {
            if let Some(twice) = bridges.insert(bridge.name.clone(), bridge) {
                return Err(format!("it has two bridges called {}", twice.name));
            }
        }
        Ok(Self(bridges))
    }
}

impl From<Ledger> for File {
    fn from(ledger: Ledger) -> Self {
        Self {
            bridges: ledger.0.into_values().collect(),
        }
    }
}

impl Ledger {
    pub fn bridges(&self) -> impl Iterator<Item = &Bridge> {
        self.0.values()
    }

    pub fn get(&self, name: &Name) -> Option<&Bridge> {
        self.0.get(name)
    }

    /// The bridge that `node` gets when it opens `place`, under `name` if it asks for one. Out of
    /// several it is the one opened last.
    pub fn found(&self, node: &str, place: &Place, name: Option<&Name>) -> Option<&Bridge> {
        self.bridges()
            .filter(|bridge| bridge.node == node && bridge.place == *place)
            .filter(|bridge| name.is_none_or(|name| *name == bridge.name))
            .max_by_key(|bridge| bridge.opened)
    }

    /// Opens a bridge, or starts the lease over of the one the machine has for the place. A new
    /// one is called `spare` unless the ask has a name. `alive` is a relay that was just reached:
    /// a bridge that has it keeps it.
    pub fn open(
        &mut self,
        ask: Ask,
        spare: Name,
        alive: Option<SocketAddr>,
        now: Timestamp,
    ) -> Result<&Bridge, Refused> {
        let found = self
            .found(&ask.node, &ask.place, ask.name.as_ref())
            .cloned();
        let until = ask
            .term
            .until(now, found.as_ref().map(|bridge| bridge.until));
        let bridge = match found {
            Some(bridge) => {
                let keeps = alive.is_some_and(|alive| bridge.far_end == FarEnd::Relay(alive));
                Bridge {
                    far_end: match keeps {
                        true => bridge.far_end,
                        false => FarEnd::Relay(ask.relay),
                    },
                    until,
                    password: ask.password.or(bridge.password),
                    host: ask.host,
                    only: ask.only.or(bridge.only),
                    ..bridge
                }
            }
            None => Bridge {
                name: ask.name.unwrap_or(spare),
                node: ask.node,
                place: ask.place,
                far_end: FarEnd::Relay(ask.relay),
                opened: now,
                until,
                password: ask.password,
                host: ask.host,
                only: ask.only,
            },
        };
        if let Some(taken) = self.0.get(&bridge.name)
            && (&taken.node, &taken.place) != (&bridge.node, &bridge.place)
        {
            return Err(Refused::Taken {
                name: taken.name.clone(),
                node: taken.node.clone(),
                place: taken.place.clone(),
            });
        }
        // whoever had the address before is gone from it, and its name must not lead to this
        // service
        for other in self.0.values_mut() {
            if other.name != bridge.name && other.far_end == FarEnd::Relay(ask.relay) {
                other.far_end = FarEnd::Gone;
            }
        }
        let entry = self.0.entry(bridge.name.clone()).insert_entry(bridge);
        Ok(entry.into_mut())
    }

    /// Until when `relay` serves `name`, or nothing when the bridge closed or has another relay.
    pub fn beat(&self, name: &Name, relay: SocketAddr, now: Timestamp) -> Option<Timestamp> {
        self.get(name)
            .filter(|bridge| bridge.far_end == FarEnd::Relay(relay) && bridge.until > now)
            .map(|bridge| bridge.until)
    }

    /// Takes note of where the network of the machine behind `name` is seen, for a bridge its
    /// devices may cross. Says whether that changed the bridge.
    pub fn follow_lan(&mut self, name: &Name, lan: &[Range]) -> bool {
        let Some(bridge) = self.0.get_mut(name) else {
            return false;
        };
        match bridge.only.as_ref().and_then(|rule| rule.moved(lan)) {
            Some(moved) => {
                bridge.only = Some(moved);
                true
            }
            None => false,
        }
    }

    /// Starts the lease of `name` over.
    pub fn extend(&mut self, name: &Name, term: Term, now: Timestamp) -> Result<&Bridge, Refused> {
        let bridge = self
            .0
            .get_mut(name)
            .ok_or_else(|| Refused::Unknown(name.clone()))?;
        bridge.until = term.until(now, Some(bridge.until));
        Ok(bridge)
    }

    pub fn close(&mut self, name: &Name) -> Result<(), Refused> {
        match self.0.remove(name) {
            Some(_) => Ok(()),
            None => Err(Refused::Unknown(name.clone())),
        }
    }

    /// Closes the bridges whose time is over.
    pub fn expire(&mut self, now: Timestamp) {
        self.0.retain(|_, bridge| bridge.until > now);
    }
}

/// When each relay was last heard of.
#[derive(Clone, Debug, Default)]
pub struct Heard(BTreeMap<SocketAddr, Timestamp>);

impl Heard {
    /// Every relay of `ledger`, as if heard of `now`.
    pub fn all(ledger: &Ledger, now: Timestamp) -> Self {
        let relays = ledger.bridges().filter_map(Bridge::relay);
        Self(relays.map(|relay| (relay, now)).collect())
    }

    pub fn hear(&mut self, relay: SocketAddr, now: Timestamp) {
        self.0.insert(relay, now);
    }

    /// Forgets the relays `ledger` has no more.
    pub fn follow(&mut self, ledger: &Ledger) {
        self.0.retain(|relay, _| {
            ledger
                .bridges()
                .any(|bridge| bridge.relay() == Some(*relay))
        });
    }

    /// Whether the relay of `bridge` was heard of lately.
    pub fn live(&self, bridge: &Bridge, now: Timestamp) -> bool {
        self.silent_at(bridge).is_some_and(|at| at > now)
    }

    /// When `bridge` counts as down if its relay stays silent.
    pub fn silent_at(&self, bridge: &Bridge) -> Option<Timestamp> {
        let heard = self.0.get(&bridge.relay()?)?;
        Some(*heard + SILENCE)
    }
}

impl Bridge {
    pub fn relay(&self) -> Option<SocketAddr> {
        match self.far_end {
            FarEnd::Relay(relay) => Some(relay),
            FarEnd::Gone => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::password;

    const LIMIT: Limit = Limit(48 * 3600);

    fn at(second: i64) -> Timestamp {
        Timestamp::from_second(1_800_000_000 + second).unwrap()
    }

    fn relay(last: u8, port: u16) -> SocketAddr {
        SocketAddr::from(([100, 64, 0, last], port))
    }

    fn name(text: &str) -> Name {
        text.parse().unwrap()
    }

    fn ask(node: &str, port: u16, relay: SocketAddr) -> Ask {
        Ask {
            node: node.to_owned(),
            place: Place::Port(port),
            relay,
            name: None,
            term: LIMIT.term(None).unwrap(),
            password: None,
            host: HostHeader::Public,
            only: None,
        }
    }

    fn named(text: &str, ask: Ask) -> Ask {
        Ask {
            name: Some(name(text)),
            ..ask
        }
    }

    /// Opens with nothing known to be alive.
    fn open(ledger: &mut Ledger, ask: Ask, spare: &str, now: Timestamp) -> Bridge {
        ledger.open(ask, name(spare), None, now).unwrap().clone()
    }

    #[test]
    fn a_new_bridge_gets_the_spare_name_or_the_one_asked_for() {
        let mut ledger = Ledger::default();
        let first = open(&mut ledger, ask("laptop", 3000, relay(2, 1)), "one", at(0));
        assert_eq!(first.name, name("one"));
        assert_eq!(first.far_end, FarEnd::Relay(relay(2, 1)));
        assert_eq!(first.until, at(48 * 3600));

        let plantao = named("plantao", ask("laptop", 3001, relay(2, 2)));
        assert_eq!(
            open(&mut ledger, plantao, "two", at(0)).name,
            name("plantao")
        );
    }

    #[test]
    fn opening_again_starts_the_lease_over_under_the_same_name() {
        let mut ledger = Ledger::default();
        open(&mut ledger, ask("laptop", 3000, relay(2, 1)), "one", at(0));
        let again = Ask {
            term: LIMIT.term(Some(60)).unwrap(),
            host: HostHeader::Local,
            ..ask("laptop", 3000, relay(2, 2))
        };
        let again = open(&mut ledger, again, "two", at(100));
        assert_eq!(again.name, name("one"));
        assert_eq!((again.opened, again.until), (at(0), at(160)));
        assert_eq!(again.host, HostHeader::Local);
        assert_eq!(again.far_end, FarEnd::Relay(relay(2, 2)));
        assert_eq!(ledger.bridges().count(), 1);
    }

    #[test]
    fn a_relay_that_is_alive_is_kept() {
        let mut ledger = Ledger::default();
        open(&mut ledger, ask("laptop", 3000, relay(2, 1)), "one", at(0));
        let again = ask("laptop", 3000, relay(2, 2));
        let kept = ledger.open(again, name("two"), Some(relay(2, 1)), at(100));
        let kept = kept.unwrap();
        assert_eq!(kept.far_end, FarEnd::Relay(relay(2, 1)));
        assert_eq!(kept.until, at(100 + 48 * 3600));
    }

    #[test]
    fn a_relay_that_is_no_longer_the_bridges_is_not_kept() {
        let mut ledger = Ledger::default();
        open(&mut ledger, ask("laptop", 3000, relay(2, 1)), "one", at(0));
        open(&mut ledger, ask("laptop", 3000, relay(2, 2)), "two", at(1));
        let again = ask("laptop", 3000, relay(2, 3));
        let taken = ledger.open(again, name("three"), Some(relay(2, 1)), at(2));
        assert_eq!(taken.unwrap().far_end, FarEnd::Relay(relay(2, 3)));
        assert_eq!(ledger.beat(&name("one"), relay(2, 2), at(2)), None);
    }

    #[test]
    fn another_name_for_the_same_port_is_another_bridge() {
        let mut ledger = Ledger::default();
        open(&mut ledger, ask("laptop", 3000, relay(2, 1)), "one", at(0));
        let plantao = named("plantao", ask("laptop", 3000, relay(2, 2)));
        open(&mut ledger, plantao, "two", at(1));
        assert_eq!(ledger.bridges().count(), 2);
        let last = open(
            &mut ledger,
            ask("laptop", 3000, relay(2, 3)),
            "three",
            at(2),
        );
        assert_eq!(last.name, name("plantao"));
    }

    #[test]
    fn the_same_port_of_another_machine_is_another_bridge() {
        let mut ledger = Ledger::default();
        open(&mut ledger, ask("laptop", 3000, relay(2, 1)), "one", at(0));
        let other = open(&mut ledger, ask("desktop", 3000, relay(3, 1)), "two", at(0));
        assert_eq!(other.name, name("two"));
        assert_eq!(ledger.bridges().count(), 2);
    }

    fn folder(node: &str, path: &str, relay: SocketAddr) -> Ask {
        Ask {
            place: Place::Files(path.to_owned().try_into().unwrap()),
            ..ask(node, 0, relay)
        }
    }

    #[test]
    fn a_folder_opened_again_has_the_same_name_and_another_one_has_its_own() {
        let mut ledger = Ledger::default();
        let site = |last| folder("laptop", "/srv/site", relay(2, last));
        assert_eq!(open(&mut ledger, site(1), "one", at(0)).name, name("one"));
        assert_eq!(open(&mut ledger, site(2), "two", at(1)).name, name("one"));
        let docs = folder("laptop", "/srv/docs", relay(2, 3));
        assert_eq!(open(&mut ledger, docs, "two", at(2)).name, name("two"));
        let taken = named("one", ask("laptop", 3000, relay(2, 4)));
        let taken = ledger.open(taken, name("three"), None, at(3)).unwrap_err();
        assert!(taken.to_string().contains("/srv/site of laptop"), "{taken}");
    }

    #[test]
    fn a_ledger_written_before_files_reads_as_ports() {
        let mut ledger = Ledger::default();
        open(&mut ledger, ask("laptop", 3000, relay(2, 1)), "one", at(0));
        let json = serde_json::to_value(&ledger).unwrap();
        assert_eq!(json["bridges"][0]["port"], 3000);
        for place in ["port", "relay"] {
            let mut json = json.clone();
            let bridge = json["bridges"][0].as_object_mut().unwrap();
            bridge.remove("port");
            bridge.insert(place.to_owned(), 3001.into());
            assert_eq!(
                serde_json::from_value::<Ledger>(json).is_ok(),
                place == "port"
            );
        }
    }

    #[test]
    fn a_name_that_leads_elsewhere_is_refused() {
        let mut ledger = Ledger::default();
        let plantao = named("plantao", ask("laptop", 3000, relay(2, 1)));
        open(&mut ledger, plantao, "one", at(0));
        let before = ledger.clone();
        for ask in [
            ask("desktop", 3000, relay(3, 1)),
            ask("laptop", 3001, relay(2, 2)),
            // not even the bridge's own relay address gives it away
            ask("laptop", 3001, relay(2, 1)),
        ] {
            let refused = ledger.open(named("plantao", ask), name("two"), None, at(1));
            assert_eq!(
                refused.unwrap_err(),
                Refused::Taken {
                    name: name("plantao"),
                    node: "laptop".to_owned(),
                    place: Place::Port(3000)
                }
            );
            assert_eq!(ledger, before);
        }
    }

    #[test]
    fn a_reused_relay_port_never_leads_an_old_name_to_a_new_service() {
        let mut ledger = Ledger::default();
        open(&mut ledger, ask("laptop", 3000, relay(2, 1)), "old", at(0));
        let new = open(&mut ledger, ask("laptop", 8080, relay(2, 1)), "new", at(1));
        assert_eq!(new.far_end, FarEnd::Relay(relay(2, 1)));
        assert_eq!(ledger.get(&name("old")).unwrap().far_end, FarEnd::Gone);
        assert_eq!(ledger.beat(&name("old"), relay(2, 1), at(1)), None);

        // the old name comes back with a relay of its own
        let back = open(
            &mut ledger,
            ask("laptop", 3000, relay(2, 2)),
            "other",
            at(2),
        );
        assert_eq!(back.name, name("old"));
        assert_eq!(back.far_end, FarEnd::Relay(relay(2, 2)));
    }

    #[test]
    fn a_password_is_replaced_by_another_and_never_dropped() {
        let mut ledger = Ledger::default();
        let (_, first) = password::mint().unwrap();
        let (_, second) = password::mint().unwrap();
        let with = |hash: &PasswordHash| Ask {
            password: Some(hash.clone()),
            ..ask("laptop", 3000, relay(2, 1))
        };
        open(&mut ledger, with(&first), "one", at(0));
        let without = open(&mut ledger, ask("laptop", 3000, relay(2, 1)), "two", at(1));
        assert_eq!(without.password, Some(first));
        let replaced = open(&mut ledger, with(&second), "two", at(2));
        assert_eq!(replaced.password, Some(second));
    }

    fn rule(tailnet: bool, lan: &[&str]) -> Rule {
        let lan = lan.iter().map(|text| text.parse().unwrap()).collect();
        Rule::new(tailnet, vec![], lan).unwrap()
    }

    #[test]
    fn a_rule_is_replaced_by_another_and_never_dropped() {
        let mut ledger = Ledger::default();
        let with = |rule: Rule| Ask {
            only: Some(rule),
            ..ask("laptop", 3000, relay(2, 1))
        };
        open(&mut ledger, with(rule(true, &[])), "one", at(0));
        let without = open(&mut ledger, ask("laptop", 3000, relay(2, 1)), "two", at(1));
        assert_eq!(without.only, Some(rule(true, &[])));
        let lan = rule(false, &["203.0.113.7"]);
        let replaced = open(&mut ledger, with(lan.clone()), "two", at(2));
        assert_eq!(replaced.only, Some(lan));
    }

    #[test]
    fn a_bridge_follows_its_lan_and_no_other_does() {
        let mut ledger = Ledger::default();
        let one = Ask {
            only: Some(rule(false, &["203.0.113.7"])),
            ..ask("laptop", 3000, relay(2, 1))
        };
        open(&mut ledger, one, "one", at(0));
        open(&mut ledger, ask("laptop", 3001, relay(2, 2)), "two", at(0));
        let seen = ["203.0.113.8".parse().unwrap()];
        assert!(ledger.follow_lan(&name("one"), &seen));
        assert!(!ledger.follow_lan(&name("one"), &seen));
        assert!(!ledger.follow_lan(&name("one"), &[]));
        let only = ledger.get(&name("one")).unwrap().only.clone();
        assert_eq!(only, Some(rule(false, &["203.0.113.8"])));
        assert!(!ledger.follow_lan(&name("two"), &seen));
        assert_eq!(ledger.get(&name("two")).unwrap().only, None);
    }

    #[test]
    fn a_ledger_that_lost_a_rule_or_a_password_is_refused() {
        let mut ledger = Ledger::default();
        open(&mut ledger, ask("laptop", 3000, relay(2, 1)), "one", at(0));
        for field in ["only", "password"] {
            let mut json = serde_json::to_value(&ledger).unwrap();
            json["bridges"][0].as_object_mut().unwrap().remove(field);
            assert!(serde_json::from_value::<Ledger>(json).is_err(), "{field}");
        }
    }

    #[test]
    fn a_beat_is_answered_to_the_bridges_own_relay_until_the_lease_is_over() {
        let mut ledger = Ledger::default();
        let short = Ask {
            term: LIMIT.term(Some(60)).unwrap(),
            ..ask("laptop", 3000, relay(2, 1))
        };
        open(&mut ledger, short, "one", at(0));
        let one = name("one");
        assert_eq!(ledger.beat(&one, relay(2, 1), at(59)), Some(at(60)));
        assert_eq!(ledger.beat(&one, relay(2, 1), at(60)), None);
        assert_eq!(ledger.beat(&one, relay(2, 2), at(1)), None);
        assert_eq!(ledger.beat(&name("two"), relay(2, 1), at(1)), None);
        ledger.close(&one).unwrap();
        assert_eq!(ledger.beat(&one, relay(2, 1), at(1)), None);
    }

    #[test]
    fn extending_counts_from_now() {
        let mut ledger = Ledger::default();
        open(&mut ledger, ask("laptop", 3000, relay(2, 1)), "one", at(0));
        let hour = LIMIT.term(Some(3600)).unwrap();
        let bridge = ledger.extend(&name("one"), hour, at(10)).unwrap();
        assert_eq!(bridge.until, at(3610));
        let unknown = ledger.extend(&name("two"), hour, at(10));
        assert_eq!(unknown.unwrap_err(), Refused::Unknown(name("two")));
    }

    #[test]
    fn a_bridge_expires_the_moment_its_lease_is_over() {
        let mut ledger = Ledger::default();
        open(&mut ledger, ask("laptop", 3000, relay(2, 1)), "one", at(0));
        ledger.expire(at(48 * 3600 - 1));
        assert_eq!(ledger.bridges().count(), 1);
        ledger.expire(at(48 * 3600));
        assert_eq!(ledger.bridges().count(), 0);
    }

    #[test]
    fn closing_twice_says_there_is_no_such_bridge() {
        let mut ledger = Ledger::default();
        open(&mut ledger, ask("laptop", 3000, relay(2, 1)), "one", at(0));
        assert_eq!(ledger.close(&name("one")), Ok(()));
        assert_eq!(
            ledger.close(&name("one")),
            Err(Refused::Unknown(name("one")))
        );
    }

    #[test]
    fn a_term_over_the_limit_is_refused_and_names_the_limit() {
        for seconds in [48 * 3600 + 1, span::EVER] {
            let refused = LIMIT.term(Some(seconds)).unwrap_err().to_string();
            assert!(refused.contains("48h"), "{refused}");
        }
        assert!(LIMIT.term(Some(48 * 3600)).is_ok());
        for limit in [LIMIT, Limit(span::EVER)] {
            assert_eq!(limit.term(Some(0)).unwrap_err(), Refused::NoTime);
        }
    }

    #[test]
    fn without_a_time_a_term_is_the_usual_one_or_the_limit_if_that_is_shorter() {
        for (limit, seconds) in [(span::EVER, 48 * 3600), (7 * 86_400, 48 * 3600), (60, 60)] {
            let until = Limit(limit).term(None).unwrap().until(at(0), None);
            assert_eq!(until, at(seconds));
        }
    }

    #[test]
    fn without_a_time_no_bridge_ends_earlier_than_before() {
        let (week, usual) = (Limit(7 * 86_400), Limit(7 * 86_400).term(None).unwrap());
        let before = Some(at(7 * 86_400));
        assert_eq!(usual.until(at(0), before), at(7 * 86_400));
        assert_eq!(usual.until(at(6 * 86_400), before), at(8 * 86_400));
        let hour = week.term(Some(3600)).unwrap();
        assert_eq!(hour.until(at(0), before), at(3600));
    }

    #[test]
    fn a_bridge_for_ever_ends_when_it_is_closed() {
        let mut ledger = Ledger::default();
        let ever = Limit(span::EVER).term(Some(span::EVER)).unwrap();
        let stays = Ask {
            term: ever,
            ..ask("laptop", 3000, relay(2, 1))
        };
        let one = name("one");
        assert_eq!(open(&mut ledger, stays, "one", at(0)).until, NEVER);
        ledger.expire(at(100 * 365 * 86_400));
        let beat = ledger.beat(&one, relay(2, 1), at(100 * 365 * 86_400));
        assert_eq!(beat, Some(NEVER));

        let json = serde_json::to_string(&ledger).unwrap();
        assert_eq!(serde_json::from_str::<Ledger>(&json).unwrap(), ledger);

        // it stays when it is opened or extended again, unless somebody asks for a time
        let usual = Limit(span::EVER).term(None).unwrap();
        let again = Ask {
            term: usual,
            ..ask("laptop", 3000, relay(2, 1))
        };
        assert_eq!(open(&mut ledger, again, "two", at(0)).until, NEVER);
        assert_eq!(ledger.extend(&one, usual, at(0)).unwrap().until, NEVER);
        let hour = LIMIT.term(Some(3600)).unwrap();
        assert_eq!(ledger.extend(&one, hour, at(0)).unwrap().until, at(3600));
        assert_eq!(ledger.extend(&one, ever, at(0)).unwrap().until, NEVER);
        ledger.close(&one).unwrap();
        assert_eq!(ledger.beat(&one, relay(2, 1), at(1)), None);
    }

    #[test]
    fn a_silent_relay_is_down_until_it_is_heard_again() {
        let mut ledger = Ledger::default();
        let bridge = open(&mut ledger, ask("laptop", 3000, relay(2, 1)), "one", at(0));
        assert!(!Heard::default().live(&bridge, at(0)));
        let mut heard = Heard::all(&ledger, at(0));
        assert!(heard.live(&bridge, at(19)));
        assert!(!heard.live(&bridge, at(20)));
        heard.hear(relay(2, 1), at(30));
        assert!(heard.live(&bridge, at(49)));
        heard.follow(&Ledger::default());
        assert!(!heard.live(&bridge, at(49)));
    }

    #[test]
    fn the_ledger_reads_back_what_it_wrote() {
        let mut ledger = Ledger::default();
        let (_, hash) = password::mint().unwrap();
        let protected = Ask {
            password: Some(hash),
            only: Some(rule(true, &["203.0.113.7"])),
            ..ask("laptop", 3000, relay(2, 1))
        };
        open(&mut ledger, protected, "one", at(0));
        open(&mut ledger, ask("laptop", 3001, relay(2, 1)), "two", at(0));
        let site = folder("laptop", "/srv/site", relay(2, 2));
        open(&mut ledger, site, "three", at(0));
        let json = serde_json::to_string(&ledger).unwrap();
        assert_eq!(serde_json::from_str::<Ledger>(&json).unwrap(), ledger);
    }

    #[test]
    fn a_ledger_with_a_name_twice_is_refused() {
        let mut ledger = Ledger::default();
        open(&mut ledger, ask("laptop", 3000, relay(2, 1)), "one", at(0));
        let mut json = serde_json::to_value(&ledger).unwrap();
        let bridges = json["bridges"].as_array_mut().unwrap();
        bridges.push(bridges[0].clone());
        assert!(serde_json::from_value::<Ledger>(json).is_err());
    }
}
