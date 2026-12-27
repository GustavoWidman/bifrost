//! A public https address for a port on any machine of a tailnet, for two days at most.
//!
//! [`ledger`] holds the rules of which bridge leads where and until when, with no IO.

pub mod api;
pub mod ledger;
pub mod name;
pub mod password;
mod random;
pub mod range;
pub mod rule;
pub mod span;
