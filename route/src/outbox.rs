//! Verify the account-scoped public outbox before using the canonical SDK operations.
use crate::{runtime::Host, session::Session};
use serde::Deserialize;

#[derive(Deserialize)]
struct Intent {
    id: String,
    wallet: String,
    chain: String,
    chain_id: u64,
    from: String,
    to: String,
    value_wei: String,
    data_hex: String,
}

/// Returns the outbox directory (`pending`, `sent` or `failed`) holding the entry.
pub fn verify_owned<H: Host>(host: &mut H, session: &Session) -> Result<&'static str, String> {
    let account = session.account.as_ref().ok_or("account binding missing")?;
    let id = session.outbox_id.as_deref().ok_or("outbox ID missing")?;
    if id.is_empty()
        || id.len() > 128
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Err("invalid outbox ID".into());
    }
    let tx = session
        .prepared_transaction
        .as_ref()
        .ok_or("prepared transaction missing")?;
    // The entry may have moved after an ambiguous broadcast. Never use `latest`.
    for state in ["pending", "sent", "failed"] {
        let path = format!(
            "wallets/{}/{}/chains/{}/outbox/{state}/{id}/intent.json",
            session.wallet, account.number, session.origin.bloom_chain
        );
        let Ok(raw) = host.vfs_read(&path, 256 * 1024) else {
            continue;
        };
        let intent: Intent =
            serde_json::from_slice(&raw).map_err(|_| "invalid Bloom outbox intent")?;
        if intent.id != id
            || intent.wallet != session.wallet
            || intent.chain != session.origin.bloom_chain
            || intent.chain_id != session.origin.expected_chain_id
            || !intent.from.eq_ignore_ascii_case(&session.wallet_address)
            || !intent.to.eq_ignore_ascii_case(&tx.to)
            || intent.value_wei != tx.value_wei
            || !intent.data_hex.eq_ignore_ascii_case(&tx.data_hex)
        {
            return Err(
                "Bloom outbox intent does not match the bound account and prepared deposit".into(),
            );
        }
        return Ok(state);
    }
    Err("owned outbox entry unavailable in the numbered account; reconcile before retrying".into())
}

#[derive(Deserialize)]
struct FailedIntent {
    #[serde(default)]
    policy_checks: Vec<PolicyCheck>,
}

#[derive(Deserialize)]
struct PolicyCheck {
    outcome: String,
}

#[derive(Deserialize)]
struct ConfirmLastError {
    #[serde(default)]
    error: String,
}

/// True only when the owned entry in `pending/` has no recorded broadcast marker.
pub fn pending_without_broadcast<H: Host>(
    host: &mut H,
    session: &Session,
) -> Result<bool, String> {
    let account = session.account.as_ref().ok_or("account binding missing")?;
    let id = session.outbox_id.as_deref().ok_or("outbox ID missing")?;
    let dir = format!(
        "wallets/{}/{}/chains/{}/outbox/pending/{id}",
        session.wallet, account.number, session.origin.bloom_chain
    );
    match host.vfs_read(&format!("{dir}/broadcast_attempted.json"), 64 * 1024) {
        Err(error) if error == "not found" => Ok(true),
        Ok(_) => Ok(false),
        Err(error) => Err(format!("cannot read Bloom broadcast marker: {error}")),
    }
}

/// True only when the owned entry in `failed/` carries evidence that nothing
/// was signed: Bloom recorded no broadcast attempt, and either the entry holds
/// a hard policy denial or `last_error.json` records an owner decline. Policy
/// checks are fixed at staging and every Bloom signing path refuses a denied
/// entry; an owner decline moves the entry to `failed/` before signing.
pub fn refused_before_signing<H: Host>(host: &mut H, session: &Session) -> Result<bool, String> {
    let account = session.account.as_ref().ok_or("account binding missing")?;
    let id = session.outbox_id.as_deref().ok_or("outbox ID missing")?;
    let dir = format!(
        "wallets/{}/{}/chains/{}/outbox/failed/{id}",
        session.wallet, account.number, session.origin.bloom_chain
    );
    // Only a missing marker proves no broadcast; any other read error is unknown.
    match host.vfs_read(&format!("{dir}/broadcast_attempted.json"), 64 * 1024) {
        Err(error) if error == "not found" => {}
        Ok(_) => return Ok(false),
        Err(error) => return Err(format!("cannot read Bloom broadcast marker: {error}")),
    }
    let raw = host.vfs_read(&format!("{dir}/intent.json"), 256 * 1024)?;
    let intent: FailedIntent =
        serde_json::from_slice(&raw).map_err(|_| "invalid Bloom outbox intent")?;
    if intent.policy_checks.iter().any(|c| c.outcome == "deny") {
        return Ok(true);
    }
    match host.vfs_read(&format!("{dir}/last_error.json"), 64 * 1024) {
        Ok(raw) => {
            let parsed: ConfirmLastError =
                serde_json::from_slice(&raw).map_err(|_| "invalid Bloom outbox last_error")?;
            let lower = parsed.error.to_ascii_lowercase();
            Ok(lower.contains("approval denied") || lower.contains("owner declined"))
        }
        Err(error) if error == "not found" => Ok(false),
        Err(error) => Err(format!("cannot read Bloom confirm error: {error}")),
    }
}
