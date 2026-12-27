//! Ranges of internet addresses, and the regexes that find them in the text of an address. The
//! proxy matches a visitor's address as text and in no other way.

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::str::FromStr;

use serde::{Deserialize, Serialize};

/// One group of an IPv6 address, as text.
const GROUP: &str = "[0-9a-f]{1,4}";

/// An address and the ones that share its first bits, like `203.0.113.0/24`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Range(Net);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Net {
    V4 {
        first: Ipv4Addr,
        /// 1 to 32.
        bits: u8,
    },
    V6 {
        first: Ipv6Addr,
        /// 1 to 8, of 16 bits each.
        groups: u8,
    },
}

impl Range {
    /// The addresses tailscale gives the devices of a tailnet.
    pub const TAILNET: [Self; 2] = [
        Self(Net::V4 {
            first: Ipv4Addr::new(100, 64, 0, 0),
            bits: 10,
        }),
        Self(Net::V6 {
            first: Ipv6Addr::new(0xfd7a, 0x115c, 0xa1e0, 0, 0, 0, 0, 0),
            groups: 3,
        }),
    ];

    /// The addresses that one household has when `ip` is one of them, if the internet leads
    /// there: all it has of IPv4, and its network of IPv6.
    pub fn household(ip: IpAddr) -> Option<Self> {
        match ip.to_canonical() {
            IpAddr::V4(ip) => {
                let [a, b, ..] = ip.octets();
                let carrier = a == 100 && (64..128).contains(&b);
                let public = !(ip.is_private()
                    || ip.is_loopback()
                    || ip.is_link_local()
                    || ip.is_multicast()
                    || ip.is_broadcast()
                    || carrier
                    || a == 0);
                public.then(|| Self::v4(ip, 32))
            }
            IpAddr::V6(ip) => {
                let public = !(ip.is_loopback()
                    || ip.is_unspecified()
                    || ip.is_multicast()
                    || ip.is_unicast_link_local()
                    || ip.is_unique_local());
                public.then(|| Self::v6(ip, 4))
            }
        }
    }

    fn v4(ip: Ipv4Addr, bits: u8) -> Self {
        let mask = u32::MAX << (32 - u32::from(bits));
        Self(Net::V4 {
            first: Ipv4Addr::from_bits(ip.to_bits() & mask),
            bits,
        })
    }

    fn v6(ip: Ipv6Addr, groups: u8) -> Self {
        let mask = u128::MAX << (128 - 16 * u32::from(groups));
        Self(Net::V6 {
            first: Ipv6Addr::from_bits(ip.to_bits() & mask),
            groups,
        })
    }

    /// A regex that matches the whole text of an address in the range and of no other address.
    /// The text is what [`IpAddr`] displays.
    pub fn regex(self) -> String {
        match self.0 {
            Net::V4 { first, bits } => regex_v4(first, usize::from(bits)),
            Net::V6 { first, groups } => regex_v6(first, usize::from(groups)),
        }
    }
}

fn regex_v4(first: Ipv4Addr, bits: usize) -> String {
    let octets = first.octets();
    let parts: Vec<String> = octets
        .iter()
        .enumerate()
        .map(|(at, octet)| match bits.saturating_sub(8 * at) {
            0 => "[0-9]{1,3}".to_owned(),
            1..8 => {
                let last = octet | (u8::MAX >> (bits - 8 * at));
                let values: Vec<String> = (*octet..=last).map(|value| value.to_string()).collect();
                format!("(?:{})", values.join("|"))
            }
            _ => octet.to_string(),
        })
        .collect();
    parts.join(r"\.")
}

/// An address has one `::` at most, for a run of two zero groups or more. The number of groups on
/// either side says which groups the run has, so there is one pattern for each place where it may
/// start and end, and no text fits the pattern of another place.
fn regex_v6(first: Ipv6Addr, known: usize) -> String {
    if known == 8 {
        return first.to_string();
    }
    let groups = first.segments();
    let text = |groups: &[u16]| {
        let groups: Vec<String> = groups.iter().map(|group| format!("{group:x}")).collect();
        groups.join(":")
    };
    // the run starts after the known groups, or there is none
    let mut patterns = vec![format!("{}:[0-9a-f:]*", text(&groups[..known]))];
    for start in 0..known {
        let before = text(&groups[..start]);
        let zeros = groups[start..known]
            .iter()
            .take_while(|group| **group == 0)
            .count();
        // it ends inside the known groups
        for end in start + 2..known.min(start + zeros + 1) {
            let after = text(&groups[end..known]);
            patterns.push(format!("{before}::{after}(?::{GROUP}){{{}}}", 8 - known));
        }
        // it ends with them, or anywhere after them
        if start + zeros == known {
            let after = 8 - known.max(start + 2);
            patterns.push(match after {
                0 => format!("{before}::"),
                _ => format!("{before}::(?:{GROUP}(?::{GROUP}){{0,{}}})?", after - 1),
            });
        }
    }
    // an IPv4 address in IPv6 has a text of its own
    if known <= 5 && groups[..known].iter().all(|group| *group == 0) {
        patterns.push(r"::ffff:[0-9]{1,3}(?:\.[0-9]{1,3}){3}".to_owned());
    }
    format!("(?:{})", patterns.join("|"))
}

impl FromStr for Range {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        let wrong = || {
            format!(
                "{text:?} is no address and no range. write it like 203.0.113.7, 203.0.113.0/24 \
                 or 2001:db8:1::/48"
            )
        };
        let (ip, length) = match text.split_once('/') {
            Some((ip, length)) => {
                let digits = !length.is_empty() && length.bytes().all(|b| b.is_ascii_digit());
                let length = length.parse::<u8>().ok().filter(|_| digits);
                (ip, Some(length.ok_or_else(wrong)?))
            }
            None => (text, None),
        };
        let ip: IpAddr = ip.parse().map_err(|_| wrong())?;
        match (ip, length) {
            (_, Some(0)) => Err(format!(
                "{text} is everyone. leave --only out to let everyone cross"
            )),
            (IpAddr::V4(ip), length @ (None | Some(1..=32))) => {
                Ok(Self::v4(ip, length.unwrap_or(32)))
            }
            (IpAddr::V4(_), Some(_)) => Err(wrong()),
            (IpAddr::V6(ip), _) if ip.to_ipv4_mapped().is_some() => Err(format!(
                "{text} is an ipv4 address in ipv6. write it as ipv4, like 203.0.113.0/24"
            )),
            (IpAddr::V6(ip), length) => match length.unwrap_or(128) {
                length @ 1..=128 if length % 16 == 0 => Ok(Self::v6(ip, length / 16)),
                _ => Err(format!(
                    "{text} can't be told apart. an ipv6 range ends in /16, /32, /48, /64, /80, \
                     /96, /112 or /128"
                )),
            },
        }
    }
}

impl TryFrom<String> for Range {
    type Error = String;

    fn try_from(text: String) -> Result<Self, String> {
        text.parse()
    }
}

impl From<Range> for String {
    fn from(range: Range) -> Self {
        range.to_string()
    }
}

impl fmt::Display for Range {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Net::V4 { first, bits: 32 } => write!(f, "{first}"),
            Net::V4 { first, bits } => write!(f, "{first}/{bits}"),
            Net::V6 { first, groups: 8 } => write!(f, "{first}"),
            Net::V6 { first, groups } => write!(f, "{first}/{}", 16 * u32::from(groups)),
        }
    }
}

#[cfg(test)]
mod tests {
    use regex::Regex;

    use super::*;

    /// A xorshift generator, so that a failure comes back on every run.
    struct Dice(u64);

    impl Dice {
        fn roll(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        fn below(&mut self, end: u64) -> u64 {
            (self.roll() >> 16) % end
        }

        fn v4(&mut self) -> u32 {
            self.roll() as u32
        }

        /// Mostly zeros and small numbers, where `::` moves around.
        fn v6(&mut self) -> u128 {
            (0..8).fold(0, |ip, _| {
                let group = match self.below(5) {
                    0..3 => 0,
                    3 => self.below(3),
                    _ => self.below(0x10000),
                };
                ip << 16 | u128::from(group)
            })
        }
    }

    fn whole(range: Range) -> Regex {
        Regex::new(&format!("^(?:{})$", range.regex())).unwrap()
    }

    #[test]
    fn the_regex_of_an_ipv4_range_agrees_with_its_bits() {
        let mut dice = Dice(0x9e37_79b9_7f4a_7c15);
        for round in 0..3200_u32 {
            let bits = round % 32 + 1;
            let mask = u32::MAX << (32 - bits);
            let start = dice.v4();
            let range: Range = format!("{}/{bits}", Ipv4Addr::from_bits(start))
                .parse()
                .unwrap();
            let regex = whole(range);
            let (first, last) = (start & mask, start | !mask);
            let mut probes = vec![first, last, first.wrapping_sub(1), last.wrapping_add(1)];
            for _ in 0..12 {
                let host = dice.v4() & !mask;
                probes.push(first | host);
                probes.push(first ^ 1 << dice.below(32));
                probes.push(dice.v4());
            }
            for probe in probes {
                let text = IpAddr::from(Ipv4Addr::from_bits(probe)).to_string();
                let inside = probe & mask == first;
                assert_eq!(regex.is_match(&text), inside, "{text} in {range}: {regex}");
            }
        }
    }

    #[test]
    fn the_regex_of_an_ipv6_range_agrees_with_its_bits() {
        let mut dice = Dice(0x2545_f491_4f6c_dd1d);
        for round in 0..8000_u32 {
            let bits = (round % 8 + 1) * 16;
            let mask = u128::MAX << (128 - bits);
            let start = dice.v6();
            let parsed = format!("{}/{bits}", Ipv6Addr::from_bits(start)).parse::<Range>();
            let Ok(range) = parsed else {
                assert!(Ipv6Addr::from_bits(start).to_ipv4_mapped().is_some());
                continue;
            };
            let regex = whole(range);
            let (first, last) = (start & mask, start | !mask);
            let mut probes = vec![first, last, first.wrapping_sub(1), last.wrapping_add(1)];
            // an IPv4 address in IPv6 is displayed in a way of its own
            probes.push(0xffff << 32 | u128::from(dice.v4()));
            for _ in 0..16 {
                let host = dice.v6() & !mask;
                probes.push(first | host);
                // one group off, and the same groups in another place
                probes.push((first | host) ^ 1 << dice.below(128));
                probes.push((first | host).rotate_right(16));
                probes.push(dice.v6());
            }
            for probe in probes {
                let text = IpAddr::from(Ipv6Addr::from_bits(probe)).to_string();
                let inside = probe & mask == first;
                assert_eq!(regex.is_match(&text), inside, "{text} in {range}: {regex}");
            }
        }
    }

    #[test]
    fn a_range_has_no_address_of_the_other_kind() {
        let v4: Range = "0.0.0.0/1".parse().unwrap();
        assert!(!whole(v4).is_match("::"));
        let v6: Range = "::/16".parse().unwrap();
        assert!(!whole(v6).is_match("0.0.0.0"));
    }

    #[test]
    fn host_bits_are_masked_away() {
        for (text, range) in [
            ("203.0.113.7", "203.0.113.7"),
            ("203.0.113.7/32", "203.0.113.7"),
            ("203.0.113.7/24", "203.0.113.0/24"),
            ("100.100.1.2/10", "100.64.0.0/10"),
            ("2001:db8:1:2::3/48", "2001:db8:1::/48"),
            ("2001:DB8::1", "2001:db8::1"),
        ] {
            assert_eq!(text.parse::<Range>().unwrap().to_string(), range);
        }
        let tailnet = Range::TAILNET.map(|range| range.to_string());
        assert_eq!(tailnet, ["100.64.0.0/10", "fd7a:115c:a1e0::/48"]);
    }

    #[test]
    fn anything_else_is_refused() {
        for text in [
            "",
            "example.com",
            "203.0.113",
            "203.0.113.0/33",
            "203.0.113.0/",
            "203.0.113.0/+8",
            "203.0.113.0/24/8",
            "2001:db8::/129",
            "::ffff:203.0.113.7",
            "::ffff:0:0/96",
        ] {
            assert!(text.parse::<Range>().is_err(), "{text:?}");
        }
        for text in ["0.0.0.0/0", "::/0"] {
            assert!(text.parse::<Range>().unwrap_err().contains("everyone"));
        }
        let lengths = "2001:db8::/56".parse::<Range>().unwrap_err();
        assert!(lengths.contains("/48, /64"), "{lengths}");
    }

    #[test]
    fn a_household_is_one_ipv4_address_or_one_ipv6_network() {
        let household = |ip: &str| Range::household(ip.parse().unwrap()).map(|r| r.to_string());
        assert_eq!(household("203.0.113.7").unwrap(), "203.0.113.7");
        assert_eq!(household("2001:db8:1:2:3::4").unwrap(), "2001:db8:1:2::/64");
        for ip in [
            "10.0.0.1",
            "172.16.0.1",
            "192.168.1.2",
            "127.0.0.1",
            "169.254.0.1",
            "100.64.0.1",
            "0.0.0.0",
            "::1",
            "::",
            "fe80::1",
            "fd7a:115c:a1e0::1",
            "::ffff:10.0.0.1",
        ] {
            assert_eq!(household(ip), None, "{ip}");
        }
    }
}
