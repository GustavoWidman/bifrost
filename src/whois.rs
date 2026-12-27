//! Who is calling from the tailnet, and whether they are let in. WireGuard vouches for a peer's
//! tailnet address, and tailscaled's LocalAPI `whois` names the node behind it.

use std::convert::Infallible;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::str::FromStr;
use std::time::Duration;

use serde::Deserialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;

use crate::range::Range;
use crate::rule;

/// Where tailscaled listens for its LocalAPI unless told otherwise.
pub const SOCKET: &str = if cfg!(target_os = "macos") {
    "/var/run/tailscaled.socket"
} else {
    "/run/tailscale/tailscaled.sock"
};

const PATIENCE: Duration = Duration::from_secs(2);
const ANSWER_BYTES: u64 = 1 << 20;

/// A tag or a user whose nodes are let in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Allow {
    /// With its `tag:`, as tailscaled has it.
    Tag(String),
    Login(String),
}

impl FromStr for Allow {
    type Err = Infallible;

    fn from_str(text: &str) -> Result<Self, Infallible> {
        Ok(match text.starts_with("tag:") {
            true => Self::Tag(text.to_owned()),
            false => Self::Login(text.to_owned()),
        })
    }
}

/// A node of the tailnet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Node {
    /// The first label of its tailnet name.
    pub name: String,
    /// Where its network is on the internet, as far as tailscale sees it.
    pub lan: Vec<Range>,
    owner: Owner,
}

/// A tagged node belongs to its tags and to no user.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Owner {
    Tags(Vec<String>),
    User(String),
}

/// Why a caller is not let in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Denied {
    /// tailscaled knows nobody at the address.
    Stranger,
    /// A node that nothing in the list lets in, by its name.
    NotAllowed(String),
    /// tailscaled could not be asked.
    Unsure(String),
}

#[derive(Clone, Debug)]
pub struct Gate {
    /// tailscaled's LocalAPI socket.
    pub socket: PathBuf,
    pub allow: Vec<Allow>,
}

impl Gate {
    /// The node at `ip`, if it is let in.
    pub async fn admit(&self, ip: IpAddr) -> Result<Node, Denied> {
        let node = tokio::time::timeout(PATIENCE, self.ask(ip.to_canonical()))
            .await
            .unwrap_or_else(|_| Err("it did not answer".to_owned()))
            .map_err(Denied::Unsure)?
            .ok_or(Denied::Stranger)?;
        match self.allow.iter().any(|allow| node.matches(allow)) {
            true => Ok(node),
            false => Err(Denied::NotAllowed(node.name)),
        }
    }

    async fn ask(&self, ip: IpAddr) -> Result<Option<Node>, String> {
        let at = |error: std::io::Error| format!("{}: {error}", self.socket.display());
        let mut stream = UnixStream::connect(&self.socket).await.map_err(at)?;
        let request = format!(
            "GET /localapi/v0/whois?addr={ip} HTTP/1.0\r\nHost: local-tailscaled.sock\r\n\r\n"
        );
        stream.write_all(request.as_bytes()).await.map_err(at)?;
        let mut answer = Vec::new();
        stream
            .take(ANSWER_BYTES)
            .read_to_end(&mut answer)
            .await
            .map_err(at)?;

        let split = answer.windows(4).position(|window| window == b"\r\n\r\n");
        let (head, body) = match split {
            Some(at) => (&answer[..at], &answer[at + 4..]),
            None => return Err("it answered something other than http".to_owned()),
        };
        let head = String::from_utf8_lossy(head);
        let status = head.split_whitespace().nth(1);
        match status.and_then(|code| code.parse::<u16>().ok()) {
            Some(200) => parse(body).map(Some),
            Some(404) => Ok(None),
            _ => Err(format!(
                "it answered {}",
                head.lines().next().unwrap_or_default()
            )),
        }
    }
}

impl Node {
    fn matches(&self, allow: &Allow) -> bool {
        match (&self.owner, allow) {
            (Owner::Tags(tags), Allow::Tag(tag)) => tags.contains(tag),
            (Owner::User(user), Allow::Login(login)) => user == login,
            _ => false,
        }
    }
}

/// The LocalAPI's whois answer.
fn parse(json: &[u8]) -> Result<Node, String> {
    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct Answer {
        node: Named,
        user_profile: Profile,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct Named {
        name: String,
        #[serde(default)]
        tags: Option<Vec<String>>,
        #[serde(default)]
        endpoints: Option<Vec<String>>,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct Profile {
        login_name: String,
    }

    let answer: Answer = serde_json::from_slice(json)
        .map_err(|error| format!("its whois answer does not parse: {error}"))?;
    let name = answer
        .node
        .name
        .split('.')
        .next()
        .filter(|label| !label.is_empty())
        .ok_or("its whois answer names no node")?;
    // an endpoint that is no address says nothing about the network
    let endpoints = answer.node.endpoints.unwrap_or_default();
    let endpoints: Vec<SocketAddr> = endpoints
        .iter()
        .filter_map(|endpoint| endpoint.parse().ok())
        .collect();
    Ok(Node {
        name: name.to_owned(),
        lan: rule::lan(&endpoints),
        owner: match answer.node.tags.filter(|tags| !tags.is_empty()) {
            Some(tags) => Owner::Tags(tags),
            None => Owner::User(answer.user_profile.login_name),
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn let_in(json: &str, allow: &str) -> bool {
        parse(json.as_bytes())
            .unwrap()
            .matches(&allow.parse().unwrap())
    }

    const TAGGED: &str = r#"{"Node": {"Name": "oracle.tail0.ts.net.", "Tags": ["tag:fleet"]},
        "UserProfile": {"LoginName": "tagged-devices"}}"#;
    const OWNED: &str = r#"{"Node": {"Name": "laptop.tail0.ts.net."},
        "UserProfile": {"LoginName": "someone@example.com"}}"#;

    #[test]
    fn a_node_is_named_by_its_first_label() {
        assert_eq!(parse(OWNED.as_bytes()).unwrap().name, "laptop");
    }

    #[test]
    fn a_nodes_lan_is_its_public_endpoints() {
        let json = OWNED.replace(
            r#"net.""#,
            r#"net.", "Endpoints": ["203.0.113.7:41641", "192.168.1.2:41641", "?"]"#,
        );
        let lan = parse(json.as_bytes()).unwrap().lan;
        assert_eq!(lan, ["203.0.113.7".parse().unwrap()]);
        assert!(parse(OWNED.as_bytes()).unwrap().lan.is_empty());
    }

    #[test]
    fn a_node_is_let_in_by_its_tag_or_its_user() {
        assert!(let_in(TAGGED, "tag:fleet"));
        assert!(!let_in(TAGGED, "tag:other"));
        assert!(let_in(OWNED, "someone@example.com"));
        assert!(!let_in(OWNED, "other@example.com"));
        assert!(!let_in(OWNED, "tag:fleet"));
    }

    #[test]
    fn a_tagged_node_is_never_let_in_by_login() {
        assert!(!let_in(TAGGED, "tagged-devices"));
    }
}
