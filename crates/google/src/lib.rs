#![forbid(unsafe_code)]
#![doc = "Google Account implementation for bifrost."]
// The crate-internal `Error` carries Gmail response bodies, error envelopes,
// and base64 source errors. It is translated to the opaque `AccountError`
// (8 bytes, `Arc<Inner>`-backed) at the protocol boundary, so the
// `result_large_err` concern only applies briefly inside this crate.
#![allow(clippy::result_large_err)]
// Give rustc room to prove Send for deeply nested account and transport
// futures when boxing them (rust-lang/rust#159228).
#![recursion_limit = "256"]

pub mod account;
mod calendar;
mod client;
mod drive;
mod encoding;
mod error;
mod gmail;
mod headers;
mod people;
mod quota;
mod transport;
mod types;

use error::{Error, Result};
