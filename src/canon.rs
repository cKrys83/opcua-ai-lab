//! Canonical JSON and hashing.
//!
//! `serde_json::Value` keeps object keys in a sorted map (the `preserve_order` feature
//! is off), so serialising a `Value` already gives one byte string per logical value.
//! Numbers are quantised before they get here.

use serde_json::Value;
use sha2::{Digest, Sha256};

pub fn canonical(value: &Value) -> String {
    serde_json::to_string(value).expect("a Value always serialises")
}

/// Short SHA-256 of the canonical form. 16 hex chars are plenty for a lab run.
pub fn hash(value: &Value) -> String {
    let digest = Sha256::digest(canonical(value).as_bytes());
    hex::encode(&digest[..8])
}

pub fn round(x: f64, decimals: i32) -> f64 {
    let k = 10f64.powi(decimals);
    let r = (x * k).round() / k;
    if r == 0.0 { 0.0 } else { r } // no negative zero in the canonical form
}
