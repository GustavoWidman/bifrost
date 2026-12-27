//! Where the keeper is, and which ports relays may take: from the environment, the user's file,
//! then the machine's.

use std::fmt;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use ureq::http::Uri;

/// The variable that names the keeper before any file does.
pub const VARIABLE: &str = "BIFROST_URL";
const MACHINE: &str = "/etc/bifrost/config.toml";

/// The keeper's address, like `http://oracle:45733`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct KeeperUrl {
    host: String,
    port: u16,
}

impl KeeperUrl {
    /// Its host and port, as the system's resolver takes them.
    pub fn target(&self) -> (&str, u16) {
        let host = self.host.strip_prefix('[');
        let host = host.and_then(|host| host.strip_suffix(']'));
        (host.unwrap_or(&self.host), self.port)
    }
}

impl FromStr for KeeperUrl {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        let wrong =
            || format!("{text:?} is no keeper's address. it looks like http://oracle:45733");
        let uri: Uri = text.parse().map_err(|_| wrong())?;
        let bare = matches!(uri.path(), "" | "/") && uri.query().is_none();
        match uri.host() {
            // the keeper speaks no tls: the tailnet encrypts what it says
            Some(host) if uri.scheme_str() == Some("http") && !host.is_empty() && bare => {
                Ok(Self {
                    host: host.to_owned(),
                    port: uri.port_u16().unwrap_or(80),
                })
            }
            _ => Err(wrong()),
        }
    }
}

impl TryFrom<String> for KeeperUrl {
    type Error = String;

    fn try_from(text: String) -> Result<Self, String> {
        text.parse()
    }
}

impl From<KeeperUrl> for String {
    fn from(url: KeeperUrl) -> Self {
        url.to_string()
    }
}

impl fmt::Display for KeeperUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "http://{}:{}", self.host, self.port)
    }
}

/// The ports a relay may listen on, like `45740-45839`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Ports {
    first: u16,
    last: u16,
}

impl Default for Ports {
    fn default() -> Self {
        Self {
            first: 45740,
            last: 45839,
        }
    }
}

impl Ports {
    pub fn contains(self, port: u16) -> bool {
        (self.first..=self.last).contains(&port)
    }

    pub fn all(self) -> Vec<u16> {
        (self.first..=self.last).collect()
    }
}

impl FromStr for Ports {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        text.split_once('-')
            .and_then(|(first, last)| Some((first.parse().ok()?, last.parse().ok()?)))
            .filter(|(first, last)| (1..=*last).contains(first))
            .map(|(first, last)| Self { first, last })
            .ok_or_else(|| format!("{text:?} is no range of ports. it looks like 45740-45839"))
    }
}

impl TryFrom<String> for Ports {
    type Error = String;

    fn try_from(text: String) -> Result<Self, String> {
        text.parse()
    }
}

impl From<Ports> for String {
    fn from(ports: Ports) -> Self {
        ports.to_string()
    }
}

impl fmt::Display for Ports {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}-{}", self.first, self.last)
    }
}

/// What a client is set to.
#[derive(Clone, Debug)]
pub struct Config {
    pub keeper: KeeperUrl,
    /// Where the keeper's address came from.
    pub source: String,
    pub ports: Ports,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
struct File {
    url: Option<KeeperUrl>,
    relay_ports: Option<Ports>,
}

impl Config {
    /// The configuration of this user on this machine.
    pub fn find() -> Result<Self, String> {
        let user = user_file(variable("XDG_CONFIG_HOME"), variable("HOME"));
        Self::from(variable(VARIABLE), user.as_deref(), Path::new(MACHINE))
    }

    fn from(url: Option<String>, user: Option<&Path>, machine: &Path) -> Result<Self, String> {
        let mut keeper = match url {
            Some(url) => {
                let url = url
                    .parse()
                    .map_err(|error| format!("{VARIABLE}: {error}"))?;
                Some((url, VARIABLE.to_owned()))
            }
            None => None,
        };
        let mut ports = None;
        for path in user.into_iter().chain([machine]) {
            let file = read(path)?;
            keeper = keeper.or(file.url.map(|url| (url, path.display().to_string())));
            ports = ports.or(file.relay_ports);
        }
        let (keeper, source) = keeper.ok_or_else(|| {
            format!(
                "no keeper is set. write `url = \"http://<the keeper>:45733\"` to {}",
                user.unwrap_or(machine).display()
            )
        })?;
        Ok(Self {
            keeper,
            source,
            ports: ports.unwrap_or_default(),
        })
    }
}

fn variable(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
}

fn user_file(config: Option<String>, home: Option<String>) -> Option<PathBuf> {
    let base = config
        .map(PathBuf::from)
        // the base directory specification has relative paths ignored
        .filter(|path| path.is_absolute())
        .or_else(|| home.map(|home| Path::new(&home).join(".config")))?;
    Some(base.join("bifrost/config.toml"))
}

fn read(path: &Path) -> Result<File, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => toml::from_str(&text).map_err(|error| format!("{}: {error}", path.display())),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(File::default()),
        Err(error) => Err(format!("cannot read {}: {error}", path.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_environment_wins_over_the_user_and_the_user_over_the_machine() {
        let dir = tempfile::tempdir().unwrap();
        let (user, machine) = (dir.path().join("user.toml"), dir.path().join("etc.toml"));
        let find = |url: Option<&str>| Config::from(url.map(str::to_owned), Some(&user), &machine);

        let missing = find(None).unwrap_err();
        assert!(
            missing.contains("url") && missing.contains("user.toml"),
            "{missing}"
        );

        std::fs::write(&machine, "url = \"http://etc:1\"\nrelay-ports = \"5-6\"").unwrap();
        let config = find(None).unwrap();
        assert_eq!(config.keeper.to_string(), "http://etc:1");
        assert!(config.source.ends_with("etc.toml"));
        assert_eq!(config.ports.to_string(), "5-6");

        std::fs::write(&user, "url = \"http://user:2\"").unwrap();
        let config = find(None).unwrap();
        assert_eq!(config.keeper.to_string(), "http://user:2");
        assert_eq!(config.ports.to_string(), "5-6");

        let config = find(Some("http://env:3")).unwrap();
        assert_eq!(config.keeper.to_string(), "http://env:3");
        assert_eq!(config.source, VARIABLE);
    }

    #[test]
    fn a_misspelt_key_is_an_error_that_names_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let user = dir.path().join("user.toml");
        std::fs::write(&user, "ulr = \"http://user:2\"").unwrap();
        let error = Config::from(None, Some(&user), Path::new("/nonexistent")).unwrap_err();
        assert!(
            error.contains("user.toml") && error.contains("ulr"),
            "{error}"
        );
    }

    #[test]
    fn the_users_file_is_where_xdg_says() {
        let file = |config: Option<&str>, home: Option<&str>| {
            user_file(config.map(str::to_owned), home.map(str::to_owned))
        };
        assert_eq!(
            file(Some("/x"), Some("/h")),
            Some("/x/bifrost/config.toml".into())
        );
        assert_eq!(
            file(None, Some("/h")),
            Some("/h/.config/bifrost/config.toml".into())
        );
        assert_eq!(file(None, None), None);
    }

    #[test]
    fn a_keepers_address_is_plain_http_to_a_host() {
        let v6: KeeperUrl = "http://[::1]:45733/".parse().unwrap();
        assert_eq!(v6.target(), ("::1", 45733));
        assert_eq!(v6.to_string(), "http://[::1]:45733");
        for text in [
            "",
            "oracle",
            "oracle:45733",
            "https://oracle",
            "http://",
            "http://a/b",
        ] {
            assert!(text.parse::<KeeperUrl>().is_err(), "{text:?}");
        }
    }

    #[test]
    fn a_range_of_ports_has_both_ends_in_order() {
        assert_eq!("7-9".parse::<Ports>().unwrap().all(), [7, 8, 9]);
        for text in ["", "7", "9-7", "0-7", "7-70000", "a-b"] {
            assert!(text.parse::<Ports>().is_err(), "{text:?}");
        }
    }
}
