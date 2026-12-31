//! A public https address for a port on any machine of a tailnet, for two days at most.
//!
//! The [`keeper`] holds the bridges and runs the proxy that serves them. On the machine that
//! opens a bridge, a [`relay`] carries the proxy's connections to the port. [`ledger`] holds the
//! rules of which bridge leads where and until when, with no IO.

pub mod api;
pub mod cli;
pub mod client;
pub mod config;
mod doctor;
pub mod door;
pub mod files;
pub mod keeper;
pub mod ledger;
pub mod name;
pub mod password;
pub mod program;
pub mod proxy;
mod random;
pub mod range;
pub mod relay;
pub mod rule;
pub mod server;
pub mod service;
pub mod span;
pub mod whois;
