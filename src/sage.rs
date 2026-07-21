use std::process::Command;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

#[derive(Debug, Clone)]
pub struct SageRpc {
    binary: String,
}

#[derive(Debug, Clone)]
pub struct SageStatus {
    pub receive_address: String,
    pub synced_coins: u32,
    pub total_coins: u32,
}

#[derive(Debug, Clone)]
pub struct SageOffer {
    pub offer: String,
    pub offer_id: String,
}

impl SageRpc {
    pub fn new(binary: impl Into<String>) -> Self {
        Self {
            binary: binary.into(),
        }
    }

    fn call(&self, method: &str, request: Value) -> Result<Value> {
        let output = Command::new(&self.binary)
            .args(["rpc", method])
            .arg(request.to_string())
            .output()
            .with_context(|| {
                format!(
                    "could not run Sage RPC client {:?}; install the matching sage-cli or pass --sage-bin",
                    self.binary
                )
            })?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            bail!("Sage RPC {method} failed: {}", stderr.trim());
        }
        match parse_json_output(&output.stdout) {
            Ok(value) => Ok(value),
            Err(error) => {
                let stderr = String::from_utf8_lossy(&output.stderr);
                if !stderr.trim().is_empty() {
                    bail!("Sage RPC {method} failed: {}", stderr.trim());
                }
                Err(error).with_context(|| format!("could not parse Sage RPC {method} response"))
            }
        }
    }

    pub fn status(&self) -> Result<SageStatus> {
        let value = self.call("get_sync_status", json!({}))?;
        let receive_address = value
            .get("receive_address")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|address| !address.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| anyhow::anyhow!("Sage RPC omitted receive_address"))?;
        let synced_coins = value
            .get("synced_coins")
            .and_then(Value::as_u64)
            .and_then(|value| value.try_into().ok())
            .ok_or_else(|| anyhow::anyhow!("Sage RPC omitted synced_coins"))?;
        let total_coins = value
            .get("total_coins")
            .and_then(Value::as_u64)
            .and_then(|value| value.try_into().ok())
            .ok_or_else(|| anyhow::anyhow!("Sage RPC omitted total_coins"))?;
        if synced_coins != total_coins {
            bail!("Sage is not fully synced ({synced_coins}/{total_coins} coins)");
        }
        Ok(SageStatus {
            receive_address,
            synced_coins,
            total_coins,
        })
    }

    pub fn make_offer(&self, gross_mojos: u64, fee_mojos: u64) -> Result<SageOffer> {
        let value = self.call("make_offer", make_offer_request(gross_mojos, fee_mojos))?;
        let offer = value
            .get("offer")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|offer| offer.starts_with("offer1"))
            .map(str::to_owned)
            .ok_or_else(|| anyhow::anyhow!("Sage RPC did not return an offer1 string"))?;
        let offer_id = value
            .get("offer_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| anyhow::anyhow!("Sage RPC did not return offer_id"))?;
        Ok(SageOffer { offer, offer_id })
    }

    pub fn check_address(&self, address: &str) -> Result<bool> {
        let value = self.call("check_address", json!({ "address": address }))?;
        parse_check_address_response(&value)
    }

    pub fn delete_offer(&self, offer_id: &str) -> Result<()> {
        self.call("delete_offer", json!({ "offer_id": offer_id }))?;
        Ok(())
    }
}

fn parse_check_address_response(value: &Value) -> Result<bool> {
    value
        .get("valid")
        .and_then(Value::as_bool)
        .ok_or_else(|| anyhow::anyhow!("Sage RPC check_address response omitted valid"))
}

pub fn make_offer_request(gross_mojos: u64, fee_mojos: u64) -> Value {
    json!({
        "requested_assets": [],
        "offered_assets": [{
            "asset_id": null,
            "hidden_puzzle_hash": null,
            "amount": gross_mojos.to_string(),
        }],
        "fee": fee_mojos.to_string(),
        "receive_address": null,
        "expires_at_second": null,
        "auto_import": true,
        "coin_ids": null,
    })
}

fn parse_json_output(stdout: &[u8]) -> Result<Value> {
    let text = std::str::from_utf8(stdout)?;
    if let Ok(value) = serde_json::from_str(text.trim()) {
        return Ok(value);
    }
    let start = text
        .find('{')
        .ok_or_else(|| anyhow::anyhow!("response did not contain JSON"))?;
    let end = text
        .rfind('}')
        .ok_or_else(|| anyhow::anyhow!("response contained incomplete JSON"))?;
    Ok(serde_json::from_str(&text[start..=end])?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_exact_one_sided_sage_offer_request() {
        assert_eq!(
            make_offer_request(8_036_000_000_000, 100_000_000),
            json!({
                "requested_assets": [],
                "offered_assets": [{
                    "asset_id": null,
                    "hidden_puzzle_hash": null,
                    "amount": "8036000000000",
                }],
                "fee": "100000000",
                "receive_address": null,
                "expires_at_second": null,
                "auto_import": true,
                "coin_ids": null,
            })
        );
    }

    #[test]
    fn parses_pretty_or_prefixed_rpc_json() {
        assert_eq!(parse_json_output(br#"{ "ok": true }"#).unwrap()["ok"], true);
        assert_eq!(
            parse_json_output(b"Sage ready\n{\"ok\":true}\n").unwrap()["ok"],
            true
        );
    }

    #[test]
    fn parses_address_ownership_result_strictly() {
        assert!(parse_check_address_response(&json!({ "valid": true })).unwrap());
        assert!(!parse_check_address_response(&json!({ "valid": false })).unwrap());
        assert!(parse_check_address_response(&json!({})).is_err());
    }
}
