//! How access requests read in a terminal.
use serde_json::Value;

use super::{clock, items, word};

/// One line per request, whether from `access` or as part of `check`.
pub fn show_access(v: &Value) -> String {
    let out: String = items(v).map(line).collect();
    match out.is_empty() {
        true => "没有申请".into(),
        false => out,
    }
}

pub(super) fn line(g: &Value) -> String {
    let until = clock(g["expires"].as_i64().unwrap_or_default());
    let state = match word(&g["status"]) {
        "pending" => "等批准".into(),
        "approved" => format!("已批准，到 {until} 为止"),
        "denied" => "被拒绝".into(),
        "revoked" => "已撤销".into(),
        "lapsed" => "没人批，已作废".into(),
        _ => "已到期".to_owned(),
    };
    format!(
        "#{}　{} → {}（{}）　{} 分钟　{state}　理由：{}\n",
        g["id"],
        word(&g["requester"]),
        word(&g["label"]),
        word(&g["owner"]),
        g["minutes"],
        word(&g["reason"]),
    )
}
