//! The names bridges are reached under, and the zone they are in.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::random;

/// The keeper's own name in the zone, which says that the way to it works.
pub const OWN: &str = "bifrost";

/// Letters and digits nobody mixes up when they read a name out.
const ALPHABET: &[u8] = b"23456789abcdefghjkmnpqrstuvwxyz";

/// One DNS label a bridge may have: 1 to 63 of a-z, 0-9 and `-`, with no `-` at either end and
/// no `--` where punycode has its own, and not the keeper's.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Name(String);

impl Name {
    /// A name like `quiet-otter-x7k2`. The words are for people, and the letters after them keep
    /// it from being guessed, as the zone's wildcard record answers for every name.
    pub fn random() -> Result<Self, String> {
        let adjective = random::pick(ADJECTIVES)?;
        let noun = random::pick(NOUNS)?;
        let tail = random::letters(ALPHABET, 4)?;
        Ok(Self(format!("{adjective}-{noun}-{tail}")))
    }

    /// The name in `text`, which is the name alone, its host or its whole address.
    pub fn from_address(text: &str) -> Result<Self, String> {
        let host = text
            .strip_prefix("https://")
            .or_else(|| text.strip_prefix("http://"))
            .unwrap_or(text);
        let label = host.split(['.', '/', ':']).next().unwrap_or(host);
        label.parse()
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for Name {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        let refuse = |why| Err(format!("{text:?} can't be a bridge's name: {why}"));
        match text {
            OWN => refuse("the keeper answers there itself"),
            _ if text.is_empty() || text.len() > 63 => refuse("it takes 1 to 63 characters"),
            _ if !text.bytes().all(in_label) => refuse("it takes a-z, 0-9 and - only"),
            _ if text.starts_with('-') || text.ends_with('-') => {
                refuse("it can't start or end with a -")
            }
            _ if text.as_bytes().get(2..4) == Some(b"--") => {
                refuse("its 3rd and 4th characters can't both be -")
            }
            _ => Ok(Self(text.to_owned())),
        }
    }
}

impl TryFrom<String> for Name {
    type Error = String;

    fn try_from(text: String) -> Result<Self, String> {
        text.parse()
    }
}

impl From<Name> for String {
    fn from(name: Name) -> Self {
        name.0
    }
}

impl fmt::Display for Name {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.pad(&self.0)
    }
}

/// The domain whose every subdomain leads to the proxy, like `preview.example.com`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Zone(String);

impl Zone {
    /// The host of `label` in this zone.
    pub fn host(&self, label: &str) -> String {
        format!("{label}.{}", self.0)
    }

    /// The public address of a bridge.
    pub fn url(&self, name: &Name) -> String {
        format!("https://{}", self.host(name.as_str()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// The zones bridges answer in, each under the same name in both.
#[derive(Clone, Debug)]
pub struct Zones {
    /// Leads to the proxy from the internet.
    pub public: Zone,
    /// Leads to the proxy by the tailnet, so that its devices come with their tailnet addresses.
    pub tailnet: Option<Zone>,
}

impl Zones {
    /// The hosts of `label`, one in each zone.
    pub fn hosts(&self, label: &str) -> Vec<String> {
        let mut hosts = vec![self.public.host(label)];
        let tailnet = self.tailnet.as_ref().filter(|zone| **zone != self.public);
        hosts.extend(tailnet.map(|zone| zone.host(label)));
        hosts
    }

    /// Whether the tailnet zone is `name` in the public one, or under it. The public wildcard
    /// record doesn't cover a name that has names of its own below it.
    pub fn hide(&self, name: &Name) -> bool {
        let host = self.public.host(name.as_str());
        self.tailnet.as_ref().is_some_and(|zone| {
            let above = zone.0.strip_suffix(&host);
            above.is_some_and(|rest| rest.is_empty() || rest.ends_with('.'))
        })
    }
}

impl FromStr for Zone {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        let label = |label: &str| {
            (1..=63).contains(&label.len())
                && label.bytes().all(in_label)
                && !label.starts_with('-')
                && !label.ends_with('-')
        };
        // the longest label and its dot must fit in front of it
        match text.len() <= 253 - 64 && text.split('.').all(label) {
            true => Ok(Self(text.to_owned())),
            false => Err("a zone is a domain in lowercase, like preview.example.com".to_owned()),
        }
    }
}

fn in_label(byte: u8) -> bool {
    matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'-')
}

#[rustfmt::skip]
const ADJECTIVES: &[&str] = &[
    "agile", "airy", "alert", "amber", "ample", "apt", "azure", "balmy", "bold", "brave", "breezy",
    "brief", "bright", "brisk", "broad", "bronze", "calm", "candid", "careful", "cheery", "chief",
    "civil", "classic", "clean", "clear", "clever", "cobalt", "cool", "copper", "coral", "cosmic",
    "cozy", "crisp", "curious", "dapper", "daring", "deep", "deft", "eager", "early", "earnest",
    "easy", "elder", "even", "exact", "fair", "famous", "fast", "fine", "firm", "fleet", "fluent",
    "fond", "frank", "free", "fresh", "frosty", "gentle", "gilded", "glad", "golden", "grand",
    "great", "green", "handy", "happy", "hardy", "hearty", "honest", "humble", "indigo", "ivory",
    "jade", "jolly", "keen", "kind", "large", "lasting", "level", "light", "lilac", "little",
    "lively", "local", "loyal", "lucid", "lucky", "lunar", "mellow", "merry", "mighty", "mild",
    "misty", "modest", "neat", "nimble", "noble", "novel", "olive", "open", "patient", "placid",
    "plain", "polite", "prime", "proud", "quick", "quiet", "rapid", "ready", "regal", "robust",
    "rosy", "round", "royal", "rustic", "sandy", "scarlet", "serene", "sharp", "shiny", "silent",
    "silver", "simple", "sleek", "smart", "smooth", "snowy", "solar", "solid", "spry", "stable",
    "steady", "still", "sturdy", "sunny", "super", "swift", "tall", "teal", "tidy", "tranquil",
    "true", "trusty", "upbeat", "vast", "velvet", "vivid", "warm", "wise", "witty", "young",
];

#[rustfmt::skip]
const NOUNS: &[&str] = &[
    "acorn", "alder", "alpaca", "aspen", "aurora", "badger", "bamboo", "basil", "bay", "beach",
    "bear", "beaver", "beetle", "birch", "bison", "bobcat", "breeze", "brook", "canary", "canyon",
    "cedar", "cherry", "cliff", "clover", "cloud", "comet", "condor", "coral", "cove", "crane",
    "creek", "cricket", "crow", "cypress", "daisy", "dawn", "deer", "delta", "dolphin", "dove",
    "dune", "eagle", "elk", "elm", "falcon", "fern", "field", "finch", "fjord", "flower", "forest",
    "fox", "frog", "garden", "gecko", "geyser", "glacier", "grove", "gull", "harbor", "hare",
    "hawk", "hazel", "heron", "hill", "horse", "ibis", "iris", "island", "ivy", "jay", "juniper",
    "kelp", "kestrel", "kiwi", "koala", "lagoon", "lake", "lark", "laurel", "leaf", "lemur",
    "lily", "lion", "llama", "lotus", "lynx", "magpie", "maple", "marsh", "marten", "meadow",
    "mesa", "meteor", "mint", "moon", "moose", "moss", "moth", "newt", "oak", "oasis", "ocean",
    "orchid", "oriole", "osprey", "otter", "owl", "palm", "panda", "pebble", "pelican", "penguin",
    "pine", "plover", "pond", "poppy", "prairie", "puffin", "quail", "rabbit", "rain", "raven",
    "reef", "reed", "ridge", "river", "robin", "sage", "salmon", "seal", "shore", "sky", "snow",
    "sparrow", "spruce", "star", "stone", "stork", "stream", "summit", "swan", "tern", "thistle",
    "tiger", "toucan", "trout", "tulip", "tundra", "turtle", "valley", "violet", "walrus", "wave",
    "whale", "willow", "wolf", "wren", "yak", "zebra",
];

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    #[test]
    fn a_dns_label_is_a_name() {
        for text in ["a", "plantao", "a-b", "7", "a--b", &"x".repeat(63)] {
            assert_eq!(text.parse::<Name>().unwrap().as_str(), text);
        }
    }

    #[test]
    fn anything_else_is_refused() {
        for text in [
            "",
            "-a",
            "a-",
            "xn--a",
            "ab--c",
            "Plantao",
            "a.b",
            "a_b",
            "a b",
            "plantão",
            "{host}",
            "bifrost",
            &"x".repeat(64),
        ] {
            assert!(text.parse::<Name>().is_err(), "{text:?}");
        }
    }

    #[test]
    fn a_name_the_tailnet_zone_is_under_is_hidden() {
        let zones = |tailnet: Option<&str>| Zones {
            public: "preview.example.com".parse().unwrap(),
            tailnet: tailnet.map(|zone| zone.parse().unwrap()),
        };
        let hides = |tailnet, name: &str| zones(tailnet).hide(&name.parse().unwrap());
        assert!(hides(Some("tail.preview.example.com"), "tail"));
        assert!(hides(Some("a.tail.preview.example.com"), "tail"));
        assert!(!hides(Some("tail.preview.example.com"), "ail"));
        assert!(!hides(Some("tail.preview.example.com"), "docs"));
        assert!(!hides(Some("preview.example.com"), "preview"));
        assert!(!hides(Some("tail.example.com"), "tail"));
        assert!(!hides(None, "tail"));
    }

    #[test]
    fn a_name_is_found_in_its_address() {
        for text in [
            "plantao",
            "plantao.preview.example.com",
            "https://plantao.preview.example.com",
            "https://plantao.preview.example.com/a/page?x=1",
        ] {
            assert_eq!(Name::from_address(text).unwrap().as_str(), "plantao");
        }
        assert!(Name::from_address("https://").is_err());
    }

    #[test]
    fn random_names_are_names_and_differ() {
        let names: BTreeSet<Name> = (0..200).map(|_| Name::random().unwrap()).collect();
        assert_eq!(names.len(), 200);
        for name in names {
            assert_eq!(name.as_str().parse(), Ok(name.clone()));
            let tail = name.as_str().rsplit('-').next().unwrap();
            assert!(
                tail.len() == 4 && !tail.contains(['0', 'o', '1', 'l', 'i']),
                "{name}"
            );
        }
    }

    #[test]
    fn the_words_are_many_and_plain() {
        for words in [ADJECTIVES, NOUNS] {
            let distinct: BTreeSet<_> = words.iter().collect();
            assert!(distinct.len() >= 128, "{}", distinct.len());
            assert_eq!(distinct.len(), words.len());
            for word in words {
                assert!(word.bytes().all(|byte| byte.is_ascii_lowercase()), "{word}");
            }
        }
    }

    #[test]
    fn a_zone_is_a_domain() {
        let zone: Zone = "preview.example.com".parse().unwrap();
        assert_eq!(
            zone.url(&"a".parse().unwrap()),
            "https://a.preview.example.com"
        );
        for text in [
            "",
            ".",
            "a..b",
            "*.example.com",
            "Example.com",
            "a{b}.com",
            "a/b",
        ] {
            assert!(text.parse::<Zone>().is_err(), "{text:?}");
        }
    }
}
