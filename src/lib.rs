//! A public https address for a port on any machine of a tailnet, for two days at most.
//!
//! The [`keeper`] holds the bridges and runs the proxy that serves them. [`ledger`] holds the rules
//! of which bridge leads where and until when, with no IO.

pub mod api;
pub mod config;
pub mod keeper;
pub mod ledger;
pub mod name;
pub mod password;
pub mod proxy;
mod random;
pub mod range;
pub mod rule;
pub mod server;
pub mod span;
pub mod whois;
