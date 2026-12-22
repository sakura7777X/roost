//! What both probes need: a results file without secrets.
use std::{fs, io::Write};

use anyhow::Result;
use serde_json::{Value, json};

/// Prints one finding and appends it to `probe-results.jsonl` in the current directory.
pub fn record(test: &str, passed: bool, details: Value) -> Result<()> {
    let line = json!({"test":test,"passed":passed,"at":shared::now(),
        "platform":shared::platform(),"details":details});
    println!("{} {test}　{details}", if passed { "通过" } else { "没过" });
    let mut file = fs::File::options()
        .create(true)
        .append(true)
        .open("probe-results.jsonl")?;
    writeln!(file, "{line}")?;
    Ok(())
}

/// Runs a test and records it either way.
pub async fn trial(test: &str, work: impl Future<Output = Result<Value>>) -> Result<bool> {
    let result = work.await;
    let passed = result.is_ok();
    let details = result.unwrap_or_else(|e| json!({"error":format!("{e:#}")}));
    record(test, passed, details)?;
    Ok(passed)
}
