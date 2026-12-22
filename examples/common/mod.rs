//! What both probes need: tokens from files, and a results file without secrets.
use std::{fs, io::Write, path::Path};

use anyhow::{Context, Result};
use serde_json::{Value, json};

pub fn secret(path: &Path) -> Result<String> {
    let text = fs::read_to_string(path).with_context(|| format!("读不到 {}", path.display()))?;
    Ok(text.trim().to_owned())
}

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
