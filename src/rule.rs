//! Who may cross a bridge that is not for everyone.

use std::fmt;
use std::net::SocketAddr;

use serde::{Deserialize, Serialize};

use crate::api;
use crate::range::Range;

/// Whom a bridge lets cross: anyone that any part of it lets in. It lets somebody in.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Parts", into = "Parts")]
pub struct Rule(Parts);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Parts {
    /// The devices of the tailnet.
    tailnet: bool,
    ranges: Vec<Range>,
    /// The public addresses the machine's network was last seen at, if its devices may cross.
    lan: Vec<Range>,
}

impl TryFrom<Parts> for Rule {
    type Error = &'static str;

    fn try_from(parts: Parts) -> Result<Self, Self::Error> {
        match parts.tailnet || !parts.ranges.is_empty() || !parts.lan.is_empty() {
            true => Ok(Self(parts)),
            false => Err("a rule that lets nobody cross is of no use"),
        }
    }
}

impl From<Rule> for Parts {
    fn from(rule: Rule) -> Self {
        rule.0
    }
}

impl Rule {
    /// `lan` is where the machine's network is seen, or empty to leave its devices out.
    pub fn new(tailnet: bool, ranges: Vec<Range>, lan: Vec<Range>) -> Result<Self, &'static str> {
        Self::try_from(Parts {
            tailnet,
            ranges,
            lan,
        })
    }

    /// Whether the devices of the tailnet are all it lets in.
    pub fn is_tailnet_alone(&self) -> bool {
        self.0.tailnet && self.0.ranges.is_empty() && self.0.lan.is_empty()
    }

    /// The rule once the machine's network is seen at `lan`, if that makes another one of it.
    pub fn moved(&self, lan: &[Range]) -> Option<Self> {
        let follows = !self.0.lan.is_empty() && !lan.is_empty() && self.0.lan != lan;
        follows.then(|| {
            Self(Parts {
                lan: lan.to_vec(),
                ..self.0.clone()
            })
        })
    }

    /// A regex that matches the whole text of the addresses that may cross.
    pub fn regex(&self) -> String {
        let tailnet = Range::TAILNET.into_iter().filter(|_| self.0.tailnet);
        let ranges = tailnet.chain(self.0.ranges.iter().chain(&self.0.lan).copied());
        let patterns: Vec<String> = ranges.map(Range::regex).collect();
        format!("^(?:{})$", patterns.join("|"))
    }

    /// The rule as clients see it, without the addresses of the machine's network.
    pub fn show(&self) -> api::Only {
        api::Only {
            tailnet: self.0.tailnet,
            lan: !self.0.lan.is_empty(),
            ranges: self.0.ranges.clone(),
        }
    }
}

/// The public addresses of a machine's network, from the endpoints tailscale sees it at.
pub fn lan(endpoints: &[SocketAddr]) -> Vec<Range> {
    let mut lan: Vec<Range> = endpoints
        .iter()
        .filter_map(|endpoint| Range::household(endpoint.ip()))
        .collect();
    lan.sort_unstable();
    lan.dedup();
    lan
}

impl fmt::Display for api::Only {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names = [(self.tailnet, "tailnet"), (self.lan, "lan")];
        let names = names.into_iter().filter(|(is, _)| *is);
        let names = names.map(|(_, name)| name.to_owned());
        let all: Vec<String> = names
            .chain(self.ranges.iter().map(Range::to_string))
            .collect();
        f.write_str(&all.join(", "))
    }
}

#[cfg(test)]
mod tests {
    use regex::Regex;

    use super::*;

    fn ranges(texts: &[&str]) -> Vec<Range> {
        texts.iter().map(|text| text.parse().unwrap()).collect()
    }

    #[test]
    fn every_part_of_a_rule_lets_somebody_in() {
        let rule = Rule::new(true, ranges(&["198.51.100.0/24"]), ranges(&["203.0.113.7"]));
        let regex = Regex::new(&rule.unwrap().regex()).unwrap();
        for ip in [
            "100.64.0.9",
            "fd7a:115c:a1e0::9",
            "198.51.100.1",
            "203.0.113.7",
        ] {
            assert!(regex.is_match(ip), "{ip}");
        }
        for ip in [
            "100.128.0.1",
            "198.51.101.1",
            "203.0.113.70",
            "1203.0.113.7",
            "",
            "::1",
        ] {
            assert!(!regex.is_match(ip), "{ip}");
        }
    }

    #[test]
    fn a_rule_that_lets_nobody_in_is_no_rule() {
        assert!(Rule::new(false, vec![], vec![]).is_err());
        let json = r#"{"tailnet": false, "ranges": [], "lan": []}"#;
        assert!(serde_json::from_str::<Rule>(json).is_err());
    }

    #[test]
    fn the_lan_moves_and_is_never_lost() {
        let rule = Rule::new(false, vec![], ranges(&["203.0.113.7"])).unwrap();
        let moved = rule.moved(&ranges(&["203.0.113.8"])).unwrap();
        assert!(moved.regex().contains(r"203\.0\.113\.8"));
        assert_eq!(rule.moved(&[]), None);
        assert_eq!(rule.moved(&ranges(&["203.0.113.7"])), None);
        let without = Rule::new(true, vec![], vec![]).unwrap();
        assert_eq!(without.moved(&ranges(&["203.0.113.8"])), None);
    }

    #[test]
    fn the_lan_is_the_same_whatever_the_order_of_the_endpoints() {
        let endpoints = |texts: &[&str]| -> Vec<SocketAddr> {
            texts.iter().map(|text| text.parse().unwrap()).collect()
        };
        let one = endpoints(&[
            "203.0.113.7:41641",
            "192.168.1.2:41641",
            "[2001:db8::1]:41641",
        ]);
        let other = endpoints(&["[2001:db8::2]:5", "203.0.113.7:41641", "203.0.113.7:9"]);
        assert_eq!(lan(&one), lan(&other));
        assert_eq!(lan(&one), ranges(&["203.0.113.7", "2001:db8::/64"]));
        assert!(lan(&endpoints(&["10.0.0.1:1"])).is_empty());
    }
}
