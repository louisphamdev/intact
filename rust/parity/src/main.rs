//! Runs a function of the port for each line of the standard input: {"f": "package.Name", "a": [arguments]}.
//! `cmd/parity` of the Go module makes the lines and runs the same functions of the Go build.

use std::io::{BufRead, Write};

use intact_core::gojson;
use serde_json::{Value, json};

#[cfg(feature = "contract")]
mod contract;
#[cfg(feature = "parts")]
mod parts;
#[cfg(feature = "store")]
mod store;
#[cfg(feature = "translate")]
mod translate;

/// The name of a function and the call of it with the arguments of a line. The result is printed with `gojson`.
type Function = (&'static str, fn(&[Value]) -> Value);

/// A result with its error, as `outcome` of cmd/parity prints it.
#[allow(dead_code, reason = "not every group has functions that fail")]
fn outcome<T: Into<Value>, E: std::fmt::Display>(result: Result<T, E>) -> Value {
    match result {
        Ok(value) => json!({"ok": value.into()}),
        Err(err) => json!({"error": err.to_string()}),
    }
}

fn main() {
    let groups: &[&[Function]] = &[
        #[cfg(feature = "parts")]
        parts::FUNCTIONS,
        #[cfg(feature = "store")]
        store::FUNCTIONS,
        #[cfg(feature = "translate")]
        translate::request::FUNCTIONS,
        #[cfg(feature = "translate")]
        translate::response::FUNCTIONS,
        #[cfg(feature = "contract")]
        contract::FUNCTIONS,
    ];
    let all: std::collections::HashMap<_, _> = groups.concat().into_iter().collect();
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    for line in std::io::stdin().lock().lines() {
        let line = gojson::parse(line.expect("a line of text").as_bytes()).expect("a line of JSON");
        let name = line["f"].as_str().expect("the name of a function");
        let function = all.get(name).unwrap_or_else(|| panic!("no function {name}"));
        out.write_all(&gojson::marshal(&function(line["a"].as_array().expect("arguments")))).expect("the output is open");
        out.write_all(b"\n").expect("the output is open");
    }
}
