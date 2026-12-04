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

fn entry_dir(session: &Session, location: &str) -> Result<String, String> {
    let account = session.account.as_ref().ok_or("account binding missing")?;
    let id = session.outbox_id.as_deref().ok_or("outbox ID missing")?;
    Ok(format!(
        "wallets/{}/{}/chains/{}/outbox/{location}/{id}",
        session.wallet, account.number, session.origin.bloom_chain
    ))
}

fn marker_absent<H: Host>(host: &mut H, path: &str, label: &str) -> Result<bool, String> {
    match host.vfs_read(path, 64 * 1024) {
        Err(error) if error == "not found" => Ok(true),
        Ok(_) => Ok(false),
        Err(error) => Err(format!("cannot read Bloom {label}: {error}")),
    }
}

/// True only when neither `broadcast_attempted.json` nor `signing_unknown.json`
/// exists for the owned entry in `location`. Any read error other than
/// not-found is returned as an error rather than treated as absence.
pub fn no_broadcast_or_signing_unknown<H: Host>(
    host: &mut H,
    session: &Session,
    location: &str,
) -> Result<bool, String> {
    let dir = entry_dir(session, location)?;
    Ok(marker_absent(
        host,
        &format!("{dir}/broadcast_attempted.json"),
        "broadcast marker",
    )? && marker_absent(
        host,
        &format!("{dir}/signing_unknown.json"),
        "signing-unknown marker",
    )?)
}

/// True only when the owned entry in `failed/` carries durable evidence that
/// nothing was signed: Bloom recorded neither `broadcast_attempted.json` nor
/// `signing_unknown.json`, and the entry holds a hard policy denial. Policy
/// checks are fixed at staging and every Bloom signing path refuses a denied
/// entry. A local `cancel.txt` alone is not durable evidence across refreshes.
pub fn refused_before_signing<H: Host>(host: &mut H, session: &Session) -> Result<bool, String> {
    if !no_broadcast_or_signing_unknown(host, session, "failed")? {
        return Ok(false);
    }
    let dir = entry_dir(session, "failed")?;
    let raw = host.vfs_read(&format!("{dir}/intent.json"), 256 * 1024)?;
    let intent: FailedIntent =
        serde_json::from_slice(&raw).map_err(|_| "invalid Bloom outbox intent")?;
    Ok(intent.policy_checks.iter().any(|c| c.outcome == "deny"))
}
