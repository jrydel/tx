//! Machine output is one JSON value on stdout. Progress always belongs on stderr.
use anyhow::Result;
use serde::Serialize;
use std::io::{self, Write};

pub fn json<T: Serialize + ?Sized>(value: &T) -> Result<()> {
    let mut out = io::stdout().lock();
    serde_json::to_writer(&mut out, value)?;
    writeln!(out)?;
    Ok(())
}

pub fn error(message: &str) {
    let _ = json(&serde_json::json!({"error": message}));
}
