//! Prepares a settlement for the backup signer, for when the enclave cannot finish. Offline:
//! it reads and writes local files and never signs, uploads or sends anything.
//!
//! 1. usd8-settlement compute_settlement ID --registry R --rpc-url U --bulk-score --output A.json
//! 2. backup_settlement typed-data A.json TYPED.json
//! 3. trezorctl ethereum sign-typed-data -n "m/44h/60h/0h/0/0" TYPED.json
//! 4. backup_settlement pack A.json SIGNER SIGNATURE TERMINAL.json
//!
//! Step 4 checks the signature and every Merkle row with the code the job API uses. It prints
//! the `settleIncident` calldata and the bucket key where the site looks for the payout proofs.
//! The signer must already be authorized: `setTeeSigner` is refused during an incident.

use alloy_primitives::{B256, Bytes, U256};
use alloy_sol_types::{SolCall, sol};
use serde_json::{Value, json};
use std::str::FromStr;
use usd8_settlement::{Address, typed_data::pools_hash};
use usd8_tee_job_api::backup_settlement_terminal;
use usd8_tee_job_api::settlement_verifier::{PromotionPolicy, verify_candidate};

sol! {
    function settleIncident(bytes32 root, uint256[] poolPayouts, bytes signature);
}

type Error = Box<dyn std::error::Error>;

fn text<'a>(artifact: &'a Value, name: &str) -> Result<&'a str, Error> {
    Ok(artifact[name].as_str().ok_or(format!("missing {name}"))?)
}

fn address(value: &str) -> Result<Address, Error> {
    Address::from_str(value).map_err(|()| format!("invalid address {value}").into())
}

fn typed_data(artifact: &Value) -> Result<Value, Error> {
    let pools = artifact["poolAddrs"]
        .as_array()
        .ok_or("missing poolAddrs")?
        .iter()
        .map(|pool| address(pool.as_str().unwrap_or_default()))
        .collect::<Result<Vec<_>, _>>()?;
    let field = |name: &str, kind: &str| json!({ "name": name, "type": kind });
    Ok(json!({
        "types": {
            "EIP712Domain": [
                field("name", "string"),
                field("version", "string"),
                field("chainId", "uint256"),
                field("verifyingContract", "address"),
            ],
            "Settlement": [
                field("incidentId", "uint256"),
                field("root", "bytes32"),
                field("unresolvedClaims", "uint256"),
                field("poolPayouts", "uint256[]"),
                field("pools", "bytes32"),
                field("claimSet", "bytes32"),
                field("teePcrHash", "bytes32"),
            ],
        },
        "primaryType": "Settlement",
        "domain": {
            "name": "DefiInsurance",
            "version": "1",
            "chainId": artifact["chainId"],
            "verifyingContract": text(artifact, "defiInsurance")?,
        },
        "message": {
            "incidentId": text(artifact, "incidentId")?,
            "root": text(artifact, "root")?,
            "unresolvedClaims": text(artifact, "unresolvedClaims")?,
            "poolPayouts": artifact["poolPayouts"],
            "pools": pools_hash(&pools),
            "claimSet": text(artifact, "claimSetHash")?,
            "teePcrHash": text(artifact, "teePcrHash")?,
        },
    }))
}

fn main() -> Result<(), Error> {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    let args = args.iter().map(String::as_str).collect::<Vec<_>>();
    let read =
        |path: &str| -> Result<Value, Error> { Ok(serde_json::from_slice(&std::fs::read(path)?)?) };
    match args.as_slice() {
        ["typed-data", artifact, output] => {
            let artifact = read(artifact)?;
            std::fs::write(output, serde_json::to_vec_pretty(&typed_data(&artifact)?)?)?;
            println!("incident {}", text(&artifact, "incidentId")?);
            println!("root     {}", text(&artifact, "root")?);
            println!("digest   {}", text(&artifact, "settlementDigest")?);
        }
        ["pack", artifact, signer, signature, output] => {
            let artifact = read(artifact)?;
            let policy = PromotionPolicy {
                chain_id: artifact["chainId"].as_u64().ok_or("missing chainId")?,
                registry: address(text(&artifact, "registry")?)?,
                defi_insurance: address(text(&artifact, "defiInsurance")?)?,
            };
            let mut signed = artifact.clone();
            signed["signer"] = json!(signer);
            signed["signature"] = json!(signature);
            let candidate = verify_candidate(&policy, text(&artifact, "incidentId")?, &signed)?;
            let call = settleIncidentCall {
                root: B256::from_str(text(&artifact, "root")?)?,
                poolPayouts: artifact["poolPayouts"]
                    .as_array()
                    .ok_or("missing poolPayouts")?
                    .iter()
                    .map(|value| U256::from_str(value.as_str().unwrap_or_default()))
                    .collect::<Result<_, _>>()?,
                signature: Bytes::from_str(signature)?,
            };
            let nonce = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos()
                .to_be_bytes();
            let (key, terminal) =
                backup_settlement_terminal(artifact.clone(), signer, signature, nonce)?;
            std::fs::write(output, serde_json::to_vec(&terminal)?)?;
            println!("signer   {}", candidate.signer());
            println!("digest   {}", candidate.digest());
            println!("to       {}", policy.defi_insurance);
            println!("calldata 0x{}", hex::encode(call.abi_encode()));
            println!("key      {key}");
        }
        _ => {
            return Err(
                "usage: typed-data ARTIFACT OUT | pack ARTIFACT SIGNER SIGNATURE OUT".into(),
            );
        }
    }
    Ok(())
}
