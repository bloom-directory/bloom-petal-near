pub use crate::runtime::{BloomHost, Host};
use crate::{
    api,
    api_types::{QuoteRequest, QuoteResponse},
    assets, evm,
    input::NewSwapRequest,
    quote_signature, render,
    session::{self, Session},
    settings::{self, PartnerJwt},
};
use petal::sdk::{EvmTransaction, OutboxInspection};
use sha2::{Digest, Sha256};

const MAX_UPSTREAM_APP_FEE_BPS: u32 = 40;
const MAX_UPSTREAM_APP_FEE_RECIPIENT_BYTES: usize = 64;

fn json<T: serde::Serialize>(value: &T) -> Result<Vec<u8>, String> {
    serde_json::to_vec(value).map_err(|e| e.to_string())
}
fn save<H: Host>(host: &mut H, s: &Session) -> Result<(), String> {
    host.put(&s.key(), &json(s)?, false)
}

pub fn load<H: Host>(host: &mut H, wallet: &str, id: &str) -> Result<Session, String> {
    let raw = host
        .get(&session::key(wallet, id), 2 * 1024 * 1024)?
        .ok_or("session not found")?;
    serde_json::from_slice(&raw).map_err(|e| format!("corrupt session: {e}"))
}
/// The 1Click credential, when this wallet has one. 1Click serves
/// unauthenticated callers at a higher platform fee, so a missing key is not a
/// gate; the quote records which path it took so the owner sees the cost.
fn jwt<H: Host>(host: &mut H) -> Result<Option<PartnerJwt>, String> {
    let private_store = host.get_secret(settings::JWT_KEY, 8192)?;
    settings::optional_partner_jwt(private_store.as_deref())
        .map(|resolved| resolved.map(|resolved| resolved.jwt))
}

fn acquire_lock<H: Host>(host: &mut H, key: &str, ttl_ms: u64) -> Result<Vec<u8>, String> {
    #[derive(serde::Serialize, serde::Deserialize)]
    struct Lock {
        owner: String,
        expires_ms: u64,
    }
    // An expired lock is reclaimable, and so is a stored value that no longer
    // parses. A value that cannot be read back as a lock is never a live one:
    // the host serializes store operations, so a reader cannot observe a
    // half-written body, and every lock this Petal writes is valid JSON. What
    // it can be is the debris of a write that died between creating the key and
    // flushing its body. Leaving that debris in place would wedge the session
    // permanently, because confirm, refresh, and abandon all take this lock
    // first and `put-new` refuses a key that exists. Reclaiming through
    // `delete-if-value` stays safe against a live contender: the compare fails
    // if anyone replaced the value in the meantime.
    if let Some(existing) = host.get(key, 1024)?
        && serde_json::from_slice::<Lock>(&existing)
            .map(|lock| lock.expires_ms <= host.now_ms())
            .unwrap_or(true)
    {
        host.delete_if(key, &existing)?;
    }
    let lock = Lock {
        owner: hex::encode(host.random(16)?),
        expires_ms: host.now_ms().saturating_add(ttl_ms),
    };
    let bytes = json(&lock)?;
    host.put_new(key, &bytes, false)?;
    Ok(bytes)
}

fn finish_locked<T>(result: Result<T, String>, release: Result<(), String>) -> Result<T, String> {
    match result {
        Err(error) => Err(error),
        Ok(value) => {
            release?;
            Ok(value)
        }
    }
}

pub fn write_api_key<H: Host>(host: &mut H, body: &[u8]) -> Result<(), String> {
    let jwt = settings::parse_jwt(body)?;
    host.put(settings::JWT_KEY, jwt.expose().as_bytes(), true)
}
pub fn credential_status<H: Host>(host: &mut H) -> Result<settings::CredentialStatus, String> {
    let private_store = host.get_secret(settings::JWT_KEY, 8192)?;
    Ok(settings::configured_status(private_store.as_deref()))
}

fn wallet_details(wallet: &str) -> Result<(), String> {
    if wallet.is_empty()
        || wallet.len() > 128
        || !wallet
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Err("wallet name is invalid".into());
    }
    // Identity is read from the authenticated numbered-account projection before
    // staging. Address syntax alone does not prove signing authority; the host
    // outbox enforces authorization for the selected account.
    Ok(())
}

fn iso_deadline(now_ms: u64, seconds: u32) -> Result<String, String> {
    let t = time::OffsetDateTime::from_unix_timestamp_nanos(
        (now_ms as i128 + seconds as i128 * 1000) * 1_000_000,
    )
    .map_err(|_| "clock out of range")?;
    t.format(&time::format_description::well_known::Rfc3339)
        .map_err(|e| e.to_string())
}
fn parse_time(value: &str) -> Result<time::OffsetDateTime, String> {
    time::OffsetDateTime::parse(value, &time::format_description::well_known::Rfc3339)
        .map_err(|_| "quote deadline is not RFC3339".into())
}
fn parse_time_ms(value: &str) -> Result<u64, String> {
    u64::try_from(parse_time(value)?.unix_timestamp_nanos() / 1_000_000)
        .map_err(|_| "quote deadline predates epoch".into())
}

fn allowed_upstream_app_fees(fees: Option<&Vec<crate::api_types::AppFee>>) -> bool {
    match fees {
        None => true,
        Some(fees) if fees.is_empty() => true,
        Some(fees) => matches!(
            fees.as_slice(),
            [fee]
                if valid_upstream_app_fee_recipient(&fee.recipient)
                    && fee.fee <= MAX_UPSTREAM_APP_FEE_BPS
                    && fee.limit_order_id.is_none()
        ),
    }
}

fn valid_upstream_app_fee_recipient(recipient: &str) -> bool {
    (2..=MAX_UPSTREAM_APP_FEE_RECIPIENT_BYTES).contains(&recipient.len())
        && recipient.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'.' | b'-' | b'_')
        })
}

fn validate_echo(
    sent: &QuoteRequest,
    got: &QuoteResponse,
    wallet: &str,
    now: u64,
) -> Result<(), String> {
    let r = &got.quote_request;
    let q = &got.quote;
    if r.dry
        || r.deposit_type != "ORIGIN_CHAIN"
        || r.refund_type != "ORIGIN_CHAIN"
        || r.recipient_type != "DESTINATION_CHAIN"
    {
        return Err("quote is not an executable origin-chain quote".into());
    }
    if r.deposit_mode.as_deref() != Some("SIMPLE")
        || r.insured.unwrap_or(false)
        || r.connected_wallets.as_ref().is_some_and(|v| !v.is_empty())
        || r.session_id.is_some()
        || r.virtual_chain_recipient.is_some()
        || r.virtual_chain_refund_recipient.is_some()
        || r.custom_recipient_msg.is_some()
        || r.referral.is_some()
        || r.rebates.as_ref().is_some_and(|v| !v.is_empty())
        || !matches!(r.confidentiality.as_deref(), None | Some("public"))
        || q.chain_deposit_addresses
            .as_ref()
            .is_some_and(|v| !v.is_empty())
        || q.virtual_chain_recipient.is_some()
        || q.virtual_chain_refund_recipient.is_some()
        || q.custom_recipient_msg.is_some()
    {
        return Err("quote contains unsupported execution metadata".into());
    }
    if !allowed_upstream_app_fees(r.app_fees.as_ref()) {
        return Err(format!(
            "quote appFees exceed policy (one unassociated fee at most {MAX_UPSTREAM_APP_FEE_BPS} bps)"
        ));
    }
    if r.swap_type != sent.swap_type
        || r.slippage_tolerance != sent.slippage_tolerance
        || r.origin_asset != sent.origin_asset
        || r.destination_asset != sent.destination_asset
        || r.amount != sent.amount
        || r.refund_to != wallet
        || r.recipient != sent.recipient
        // 1Click echoes `.140Z` for a sent `.14Z`; compare instants, not text.
        || parse_time(&r.deadline)? != parse_time(&sent.deadline)?
        || r.quote_waiting_time_ms != sent.quote_waiting_time_ms
    {
        return Err("quote echoed different execution fields".into());
    }
    let deposit = q
        .deposit_address
        .as_deref()
        .ok_or("quote has no deposit address")?;
    assets::validate_address(deposit)?;
    if q.deposit_memo.as_deref().is_some_and(|v| !v.is_empty()) {
        return Err("EVM origin quote unexpectedly requires a memo".into());
    }
    for (name, value) in [
        ("amountIn", &q.amount_in),
        ("amountOut", &q.amount_out),
        ("minAmountIn", &q.min_amount_in),
        ("minAmountOut", &q.min_amount_out),
    ] {
        if !crate::input::canonical_amount(value) {
            return Err(format!("quote {name} is not a positive integer"));
        }
    }
    // Fees do not feed the transaction, but the plan shows them to the owner
    // at the moment of approval, so an unreadable one ends the swap too.
    for (name, value) in [
        ("refundFee", &q.refund_fee),
        ("withdrawFee", &q.withdraw_fee),
    ] {
        if let Some(value) = value
            && !crate::input::canonical_fee(value)
        {
            return Err(format!("quote {name} is not a non-negative integer"));
        }
    }
    let u = |v: &str| {
        alloy::primitives::U256::from_str_radix(v, 10)
            .map_err(|_| "quote amount exceeds uint256".to_string())
    };
    if u(&q.min_amount_in)? > u(&q.amount_in)? || u(&q.min_amount_out)? > u(&q.amount_out)? {
        return Err("quote minimum exceeds quoted amount".into());
    }
    let deadline = parse_time_ms(q.deadline.as_deref().ok_or("quote has no deadline")?)?;
    if deadline < now.saturating_add(120_000) {
        return Err("quote deadline is too close or expired".into());
    }
    if let Some(inactive) = &q.time_when_inactive
        && parse_time_ms(inactive)? <= now
    {
        return Err("quote deposit address is inactive".into());
    }
    Ok(())
}

fn parse_hex_quantity(raw: &str) -> Result<alloy::primitives::U256, String> {
    let s: String = serde_json::from_str(raw).map_err(|_| "RPC result is not a string")?;
    alloy::primitives::U256::from_str_radix(s.strip_prefix("0x").unwrap_or(&s), 16)
        .map_err(|_| "RPC result is not a hex quantity".into())
}
fn eth_call<H: Host>(
    host: &mut H,
    chain: &str,
    to: &str,
    data: &str,
) -> Result<alloy::primitives::U256, String> {
    let p = serde_json::json!([{"to":to,"data":data},"latest"]).to_string();
    parse_hex_quantity(&host.chain_read(chain, "eth_call", &p)?)
}
fn address_word(address: &str) -> Result<String, String> {
    assets::validate_address(address)?;
    Ok(format!("{:0>64}", address[2..].to_ascii_lowercase()))
}

fn preflight<H: Host>(
    host: &mut H,
    origin: &assets::ResolvedOrigin,
    wallet_id: &str,
    wallet: &str,
    account: u32,
    amount: &str,
) -> Result<(), String> {
    const MIN_GAS_RESERVE_WEI: u64 = 100_000_000_000_000;
    let chain_id =
        parse_hex_quantity(&host.chain_read(&origin.bloom_chain, "eth_chainId", "[]")?)?;
    if chain_id != alloy::primitives::U256::from(origin.expected_chain_id) {
        return Err("live chain ID does not match origin token".into());
    }
    let balance = host.vfs_read(
        &format!(
            "wallets/{wallet_id}/{account}/chains/{}/balance.raw",
            origin.bloom_chain
        ),
        128,
    )?;
    let native = alloy::primitives::U256::from_str_radix(
        std::str::from_utf8(&balance)
            .map_err(|_| "balance is not UTF-8")?
            .trim(),
        10,
    )
    .map_err(|_| "balance is not a decimal quantity")?;
    let wanted = alloy::primitives::U256::from_str_radix(amount, 10)
        .map_err(|_| "amount exceeds uint256")?;
    if let Some(contract) = &origin.contract_address {
        if native < alloy::primitives::U256::from(MIN_GAS_RESERVE_WEI) {
            return Err("wallet native balance is below the conservative gas reserve".into());
        }
        let code: String = serde_json::from_str(&host.chain_read(
            &origin.bloom_chain,
            "eth_getCode",
            &serde_json::json!([contract, "latest"]).to_string(),
        )?)
        .map_err(|_| "code result invalid")?;
        if code == "0x" || code == "0x0" {
            return Err("origin token contract has no code".into());
        }
        if eth_call(host, &origin.bloom_chain, contract, "0x313ce567")?
            != alloy::primitives::U256::from(origin.decimals)
        {
            return Err("token decimals do not match 1Click metadata".into());
        }
        let balance = eth_call(
            host,
            &origin.bloom_chain,
            contract,
            &format!("0x70a08231{}", address_word(wallet)?),
        )?;
        if balance < wanted {
            return Err("insufficient token balance".into());
        }
    } else if native < wanted.saturating_add(alloy::primitives::U256::from(MIN_GAS_RESERVE_WEI)) {
        return Err("insufficient native balance after reserving gas".into());
    }
    Ok(())
}

/// The 1Click blockchain code an asset settles on, for the venue policy's
/// destination check. An asset the venue does not list is reported as unknown,
/// which only matters when a wallet restricts destinations.
fn destination_chain_code(tokens: &[crate::api_types::TokenResponse], asset_id: &str) -> String {
    tokens
        .iter()
        .find(|token| token.asset_id == asset_id)
        .map(|token| token.blockchain.clone())
        .unwrap_or_else(|| "unknown".to_string())
}

/// The venue policy view of a stored session.
fn session_context(session: &Session) -> crate::policy::SwapContext<'_> {
    crate::policy::SwapContext {
        wallet_address: &session.wallet_address,
        recipient: &session.quote.quote_request.recipient,
        slippage_bps: session.quote.quote_request.slippage_tolerance,
        origin_chain: &session.origin.bloom_chain,
        destination_chain: session.destination_chain.as_deref().unwrap_or("unknown"),
        origin_asset: &session.origin.asset_id,
        amount_in: Some(&session.quote.quote.amount_in),
        amount_in_usd: Some(&session.quote.quote.amount_in_usd),
        deposit_address: session.quote.quote.deposit_address.as_deref(),
    }
}

/// Evaluate the wallet's venue policy and refuse on the first denial. The
/// checks are returned so they can be stored and shown in the plan.
fn enforce_venue_policy(
    policy: &crate::policy::VenuePolicy,
    ctx: &crate::policy::SwapContext<'_>,
) -> Result<serde_json::Value, String> {
    let checks = crate::policy::evaluate(policy, ctx);
    match crate::policy::deny_reason(&checks) {
        Some(reason) => Err(reason),
        None => Ok(checks),
    }
}

fn swap_link(wallet: &str, account: u32, id: &str) -> String {
    format!("swaps/{wallet}/{account}/{id}")
}

/// Derive the presentation link from the trusted current account context.
pub fn project_latest(wallet: &str, account: u32, raw: &[u8]) -> Result<Vec<u8>, String> {
    let mut latest: serde_json::Value =
        serde_json::from_slice(raw).map_err(|e| format!("invalid latest swap: {e}"))?;
    let id = latest
        .get("id")
        .and_then(serde_json::Value::as_str)
        .ok_or("latest swap has no id")?;
    if !(8..=64).contains(&id.len())
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Err("latest swap has invalid id".into());
    }
    let path = swap_link(wallet, account, id);
    latest["path"] = serde_json::Value::String(path);
    serde_json::to_vec(&latest).map_err(|e| e.to_string())
}

pub fn create<H: Host>(host: &mut H, wallet: &str, body: &[u8]) -> Result<String, String> {
    create_for_account(host, wallet, 0, body)
}

pub fn create_for_account<H: Host>(
    host: &mut H,
    wallet: &str,
    account: u32,
    body: &[u8],
) -> Result<String, String> {
    create_with_verifier_for_account(host, wallet, account, body, |quote| {
        quote_signature::verify(quote).map_err(|e| e.to_string())
    })
}

#[cfg(test)]
fn create_with_verifier<H: Host, V: Fn(&QuoteResponse) -> Result<String, String>>(
    host: &mut H,
    wallet: &str,
    body: &[u8],
    verifier: V,
) -> Result<String, String> {
    create_with_verifier_for_account(host, wallet, 0, body, verifier)
}

fn create_with_verifier_for_account<H: Host, V: Fn(&QuoteResponse) -> Result<String, String>>(
    host: &mut H,
    wallet: &str,
    account_number: u32,
    body: &[u8],
    verifier: V,
) -> Result<String, String> {
    if body.len() > crate::input::MAX_SWAP_REQUEST_BYTES {
        return Err(format!(
            "swap request is {} bytes; the limit is {}",
            body.len(),
            crate::input::MAX_SWAP_REQUEST_BYTES
        ));
    }
    let req: NewSwapRequest =
        serde_json::from_slice(body).map_err(|e| format!("swap request JSON: {e}"))?;
    req.validate()?;
    wallet_details(wallet)?;
    let account = crate::accounts::AccountBinding {
        number: account_number,
    };
    crate::accounts::require_active_evm_key(host, wallet, account_number)?;
    let wallet_address = crate::accounts::address_for_account(host, wallet, account_number)?;
    if req
        .refund_to
        .as_deref()
        .is_some_and(|v| !v.eq_ignore_ascii_case(&wallet_address))
    {
        return Err("refund_to must equal the selected wallet address".into());
    }
    let venue_policy = crate::policy::load(host, wallet)?;
    if !venue_policy.venue.enabled {
        return Err("venue policy denied [venue.enabled]: NEAR Intents swaps are disabled in this wallet's venue policy".into());
    }
    let jwt = jwt(host)?;
    let (tokens, _raw_tokens) = api::tokens(host)?;
    let token = tokens
        .iter()
        .find(|t| t.asset_id == req.origin_asset)
        .cloned()
        .ok_or("origin asset not found")?;
    let origin = assets::resolve(&tokens, &req.origin_asset)?;
    let destination_chain = destination_chain_code(&tokens, &req.destination_asset);
    // Refuse a swap the wallet's own rules forbid before asking for a quote.
    enforce_venue_policy(
        &venue_policy,
        &crate::policy::SwapContext {
            wallet_address: &wallet_address,
            recipient: &req.recipient,
            slippage_bps: req.slippage_bps,
            origin_chain: &origin.bloom_chain,
            destination_chain: &destination_chain,
            origin_asset: &req.origin_asset,
            amount_in: None,
            amount_in_usd: None,
            deposit_address: None,
        },
    )?;
    let now = host.now_ms();
    let id = req.session_id.clone();
    let reservation = format!("swaps/{wallet}/{id}/reservation");
    host.put_new(&reservation, &Sha256::digest(body), false)
        .map_err(|_| {
            "session_id already exists; inspect the existing session instead".to_string()
        })?;
    let lock = format!("locks/swaps/{wallet}/{id}");
    let lock_token = acquire_lock(host, &lock, 60_000)?;
    let sent = QuoteRequest {
        dry: false,
        deposit_mode: Some("SIMPLE".into()),
        insured: None,
        swap_type: req.swap_type.clone(),
        slippage_tolerance: req.slippage_bps,
        origin_asset: req.origin_asset.clone(),
        deposit_type: "ORIGIN_CHAIN".into(),
        destination_asset: req.destination_asset.clone(),
        amount: req.amount.clone(),
        refund_to: wallet_address.clone(),
        refund_type: "ORIGIN_CHAIN".into(),
        recipient: req.recipient.clone(),
        connected_wallets: None,
        session_id: None,
        virtual_chain_recipient: None,
        virtual_chain_refund_recipient: None,
        custom_recipient_msg: None,
        recipient_type: "DESTINATION_CHAIN".into(),
        deadline: iso_deadline(now, req.deadline_seconds)?,
        confidentiality: None,
        referral: None,
        rebates: None,
        quote_waiting_time_ms: Some(req.quote_waiting_time_ms),
        app_fees: None,
    };
    let result: Result<String, String> = (|| {
        let authenticated = jwt.is_some();
        let (quote, raw) = api::quote(host, jwt.as_ref(), &sent)?;
        // Retain bounded, private evidence before validation so a signed quote
        // rejected by policy can be reviewed without rerunning it.
        host.put(&format!("swaps/{wallet}/{id}/quote.raw.json"), &raw, false)?;
        let hash = verifier(&quote)?;
        validate_echo(&sent, &quote, &wallet_address, now)?;
        // The quote decides the amount, its valuation, and the deposit address,
        // so the remaining venue checks run against the signed quote.
        let quoted = crate::policy::SwapContext {
            wallet_address: &wallet_address,
            recipient: &req.recipient,
            slippage_bps: req.slippage_bps,
            origin_chain: &origin.bloom_chain,
            destination_chain: &destination_chain,
            origin_asset: &req.origin_asset,
            amount_in: Some(&quote.quote.amount_in),
            amount_in_usd: Some(&quote.quote.amount_in_usd),
            deposit_address: quote.quote.deposit_address.as_deref(),
        };
        let policy_checks = enforce_venue_policy(&venue_policy, &quoted)?;
        preflight(
            host,
            &origin,
            wallet,
            &wallet_address,
            account_number,
            &quote.quote.amount_in,
        )?;
        let mut s = Session {
            schema_version: 2,
            id: id.clone(),
            wallet: wallet.into(),
            wallet_address,
            account: Some(account),
            created_ms: now,
            updated_ms: now,
            state: "quoted".into(),
            request: req,
            origin_token: token,
            origin,
            quote,
            quote_hash: hash,
            quote_verified: true,
            policy_checks: Some(policy_checks),
            destination_chain: Some(destination_chain.clone()),
            quote_authenticated: Some(authenticated),
            prepared_transaction: None,
            prepared_digest: None,
            plan_md: None,
            staging_started: false,
            outbox_id: None,
            outbox_state: None,
            origin_tx_hash: None,
            outbox_receipt: None,
            approval: None,
            deposit_submit_state: None,
            upstream_status: None,
            upstream_updated_at: None,
            swap_details: None,
            last_error: None,
            history: vec![],
        };
        s.transition(now, "quoted", "verified 1Click quote persisted");
        save(host, &s)?;
        host.put(
            &format!("swaps/{wallet}/latest"),
            serde_json::to_string(
                &serde_json::json!({"id":id,"path":swap_link(wallet, account_number, &id)}),
            )
            .unwrap()
            .as_bytes(),
            false,
        )?;
        Ok(id.clone())
    })();
    if let Err(error) = &result {
        let failure = session::FailedSession {
            schema_version: 2,
            id: id.clone(),
            wallet: wallet.into(),
            created_ms: now,
            updated_ms: host.now_ms(),
            state: "quote_failed".into(),
            last_error: crate::redaction::sanitize_message(error),
        };
        let _ = host.put(
            &session::failure_key(wallet, &id),
            &json(&failure).unwrap_or_default(),
            false,
        );
        let latest = serde_json::to_vec(
            &serde_json::json!({"id":id,"path":swap_link(wallet, account_number, &id)}),
        )
        .unwrap();
        let _ = host.put(&format!("swaps/{wallet}/latest"), &latest, false);
    }
    let _ = host.delete_if(&lock, &lock_token);
    result
}

#[derive(serde::Deserialize)]
struct Confirm {
    confirm: bool,
    #[serde(default)]
    acknowledge_warnings: bool,
}
fn confirmation(body: &[u8]) -> Result<Confirm, String> {
    let t = std::str::from_utf8(body)
        .map_err(|_| "confirmation must be UTF-8")?
        .trim();
    if matches!(t, "confirm" | "y") {
        Ok(Confirm {
            confirm: true,
            acknowledge_warnings: false,
        })
    } else {
        let c: Confirm = serde_json::from_str(t)
            .map_err(|_| "confirmation requires confirm, y, or JSON confirmation")?;
        if !c.confirm {
            Err("confirm must be true".into())
        } else {
            Ok(c)
        }
    }
}

pub fn confirm<H: Host>(host: &mut H, wallet: &str, id: &str, body: &[u8]) -> Result<(), String> {
    confirm_with_verifier(host, wallet, id, body, |quote| {
        quote_signature::verify(quote).map_err(|e| e.to_string())
    })
}

fn confirm_with_verifier<H: Host, V: Fn(&QuoteResponse) -> Result<String, String>>(
    host: &mut H,
    wallet: &str,
    id: &str,
    body: &[u8],
    verifier: V,
) -> Result<(), String> {
    let c = confirmation(body)?;
    let lock_key = format!("locks/swaps/{wallet}/{id}");
    let lock_token = acquire_lock(host, &lock_key, 120_000)?;
    let result = (|| {
        let now = host.now_ms();
        let mut s = load(host, wallet, id)?;
        crate::accounts::revalidate(host, &s)?;
        if s.terminal() {
            return Err("session is terminal".into());
        }
        if matches!(
            s.state.as_str(),
            "deposit_broadcast_pending" | "deposit_sent" | "pending_deposit"
        ) {
            let (i, location, refused) = inspect_owned(host, &s)?;
            if location == "pending" {
                // Entry is still in pending/ (e.g. a transient pre-signing
                // error, or a failed broadcast where Bloom kept the attempt
                // marker hash). While the quote is still valid, re-call
                // tx_confirm for the same outbox id so Bloom resumes, resends
                // the same signed bytes, reconciles, or refuses using its
                // durable state.
                if let Err(err) =
                    validate_echo(&s.quote.quote_request, &s.quote, &s.wallet_address, now)
                        .and_then(|()| verifier(&s.quote).map(|_| ()))
                {
                    if i.tx_hash.is_none() && s.origin_tx_hash.is_none() {
                        return Err(err);
                    }
                } else {
                    let id = s.outbox_id.clone().ok_or("outbox ID missing")?;
                    return confirm_outbox_entry(host, &mut s, &id, c.acknowledge_warnings, now);
                }
            }
            record_inspection(host, &mut s, i, refused);
            return save(host, &s);
        }
        validate_echo(&s.quote.quote_request, &s.quote, &s.wallet_address, now)?;
        verifier(&s.quote)?;
        // The venue policy may have been tightened since the quote, so it is
        // enforced again before anything is prepared, staged, or submitted.
        //
        // The outcome is stored before a denial is returned. policy_check.json
        // and the plan are the record of why a confirm was refused, and
        // returning first would leave them showing the passing result from the
        // quote — misleading exactly when something was denied.
        let venue = crate::policy::load(host, wallet)?;
        let checks = crate::policy::evaluate(&venue, &session_context(&s));
        s.policy_checks = Some(checks.clone());
        if let Some(reason) = crate::policy::deny_reason(&checks) {
            s.last_error = Some(crate::redaction::sanitize_message(&reason));
            save(host, &s)?;
            return Err(reason);
        }
        match s.state.as_str() {
            "quoted" => {
                preflight(
                    host,
                    &s.origin,
                    &s.wallet,
                    &s.wallet_address,
                    s.account.as_ref().ok_or("account binding missing")?.number,
                    &s.quote.quote.amount_in,
                )?;
                let tx = evm::prepare(
                    s.origin.contract_address.as_deref(),
                    s.quote.quote.deposit_address.as_deref().unwrap(),
                    &s.quote.quote.amount_in,
                )?;
                let digest = hex::encode(Sha256::digest(json(
                    &serde_json::json!({"petal":"near-intents","session":s.id,"wallet":s.wallet,"wallet_address":s.wallet_address,"account":s.account,"chain":s.origin.bloom_chain,"chain_id":s.origin.expected_chain_id,"asset":s.origin.asset_id,"contract":s.origin.contract_address,"deposit":s.quote.quote.deposit_address,"amount":s.quote.quote.amount_in,"transaction":tx,"correlation_id":s.quote.correlation_id,"quote_hash":s.quote_hash,"signature":s.quote.signature,"deadline":s.quote.quote.deadline,"destination":s.quote.quote_request.destination_asset,"recipient":s.quote.quote_request.recipient,"min_output":s.quote.quote.min_amount_out,"refund":s.quote.quote_request.refund_to}),
                )?));
                s.prepared_transaction = Some(tx);
                s.prepared_digest = Some(digest);
                s.transition(now, "prepared", "immutable deposit transaction prepared");
                save(host, &s)
            }
            "prepared" => {
                preflight(
                    host,
                    &s.origin,
                    &s.wallet,
                    &s.wallet_address,
                    s.account.as_ref().ok_or("account binding missing")?.number,
                    &s.quote.quote.amount_in,
                )?;
                s.staging_started = true;
                s.transition(
                    now,
                    "staging_started",
                    "durable ambiguity marker before outbox stage",
                );
                save(host, &s)?;
                let tx = s
                    .prepared_transaction
                    .clone()
                    .ok_or("prepared transaction missing")?;
                match host.tx_stage(&EvmTransaction {
                    wallet: s.wallet.clone(),
                    chain: s.origin.bloom_chain.clone(),
                    to: tx.to,
                    value_wei: tx.value_wei,
                    data_hex: tx.data_hex,
                    nonce: None,
                    max_fee_per_gas: None,
                    max_priority_fee_per_gas: None,
                }) {
                    Ok(staged) => {
                        s.outbox_id = Some(staged.outbox_id);
                        s.plan_md = Some(staged.plan_md);
                        s.approval=staged.approval.map(|a|serde_json::json!({"action_id":a.action_id,"expires_ms":a.expires_ms}));
                        s.staging_started = false;
                        s.transition(now, "staged", "Bloom outbox transaction staged");
                        save(host, &s)
                    }
                    Err(e) => {
                        s.transition(
                            now,
                            "staging_ambiguous",
                            "outbox stage returned without durable id",
                        );
                        s.last_error = Some(crate::redaction::sanitize_message(&e));
                        save(host, &s)?;
                        Err("outbox staging is ambiguous; manual recovery required".into())
                    }
                }
            }
            "staged" | "approval_required" => {
                preflight(
                    host,
                    &s.origin,
                    &s.wallet,
                    &s.wallet_address,
                    s.account.as_ref().ok_or("account binding missing")?.number,
                    &s.quote.quote.amount_in,
                )?;
                crate::outbox::verify_owned(host, &s)?;
                let id = s.outbox_id.clone().ok_or("outbox ID missing")?;
                s.transition(
                    now,
                    "deposit_broadcast_pending",
                    "durable marker before confirmation; reconcile on ambiguous result",
                );
                save(host, &s)?;
                confirm_outbox_entry(host, &mut s, &id, c.acknowledge_warnings, now)
            }
            "staging_started" | "staging_ambiguous" => {
                Err("prior staging may have succeeded; refusing to restage".into())
            }
            _ => Err(format!("confirm cannot advance state {}", s.state)),
        }
    })();
    let release = host.delete_if(&lock_key, &lock_token);
    finish_locked(result, release)
}

fn confirm_outbox_entry<H: Host>(
    host: &mut H,
    s: &mut Session,
    id: &str,
    acknowledge_warnings: bool,
    now: u64,
) -> Result<(), String> {
    let out = match host.tx_confirm(&s.wallet, &s.origin.bloom_chain, id, acknowledge_warnings) {
        Ok(out) => out,
        Err(err) => {
            s.last_error = Some(crate::redaction::sanitize_message(&err));
            // If inspect_owned fails here, leave the swap in
            // deposit_broadcast_pending with last_error set so the next confirm
            // or refresh can re-inspect and recover.
            if let Ok((i, _, true)) = inspect_owned(host, s) {
                record_inspection(host, s, i, true);
            }
            save(host, s)?;
            return Err(err);
        }
    };
    s.plan_md = Some(out.plan_md);
    s.approval = out
        .approval
        .map(|a| serde_json::json!({"action_id":a.action_id,"expires_ms":a.expires_ms}));
    s.last_error = None;
    let next = if s.approval.is_some() {
        "approval_required"
    } else if s.state == "deposit_sent" {
        "deposit_sent"
    } else if s.state == "pending_deposit" {
        "pending_deposit"
    } else {
        "deposit_broadcast_pending"
    };
    s.transition(now, next, "Bloom outbox confirmation advanced");
    save(host, s)
}

/// Inspects the owned outbox entry. Requires Bloom 0.4.2 or later: an entry in
/// `failed/` with no transaction hash, no `broadcast_attempted.json` marker,
/// and state other than `signing_unknown` was refused or cancelled before
/// signing.
fn inspect_owned<H: Host>(
    host: &mut H,
    s: &Session,
) -> Result<(OutboxInspection, &'static str, bool), String> {
    let location = crate::outbox::verify_owned(host, s)?;
    let id = s.outbox_id.clone().ok_or("outbox ID missing")?;
    let i = host.tx_inspect(&s.wallet, &s.origin.bloom_chain, &id)?;
    let refused = location == "failed"
        && i.state != "signing_unknown"
        && i.tx_hash.is_none()
        && s.origin_tx_hash.is_none()
        && crate::outbox::no_broadcast_in_failed(host, s)?;
    Ok((i, location, refused))
}

fn inspect_outbox<H: Host>(host: &mut H, s: &mut Session) -> Result<(), String> {
    let (i, _, refused) = inspect_owned(host, s)?;
    record_inspection(host, s, i, refused);
    save(host, s)
}

fn record_inspection<H: Host>(host: &mut H, s: &mut Session, i: OutboxInspection, refused: bool) {
    // Normalize refused entries (policy-denied, declined, or cancelled before
    // signing) to `failed`.
    s.outbox_state = Some(if refused {
        "failed".into()
    } else {
        i.state.clone()
    });
    if let Some(hash) = i.tx_hash {
        s.origin_tx_hash = Some(hash);
    }
    if let Some(receipt) = i.receipt_json.as_deref() {
        s.outbox_receipt = render::sanitize_outbox_receipt(receipt);
    }
    let now = host.now_ms();
    if refused {
        s.transition(
            now,
            "deposit_failed",
            "Bloom refused the outbox transaction before broadcast",
        )
    } else if matches!(i.state.as_str(), "reverted" | "failed" | "cancelled")
        // Bloom reports every entry in failed/ as failed, including one swept
        // after a lost broadcast reply; only a mined receipt makes it final.
        && i.receipt_json.is_some()
    {
        s.transition(now, "deposit_failed", "Bloom outbox reported failure")
    } else if s.origin_tx_hash.is_some() {
        s.transition(now, "deposit_sent", "origin transaction hash observed")
    }
}

pub fn refresh<H: Host>(host: &mut H, wallet: &str, id: &str, body: &[u8]) -> Result<(), String> {
    refresh_with_verifier(host, wallet, id, body, |quote| {
        quote_signature::verify(quote).map_err(|e| e.to_string())
    })
}

fn refresh_with_verifier<H: Host, V: Fn(&QuoteResponse) -> Result<String, String>>(
    host: &mut H,
    wallet: &str,
    id: &str,
    body: &[u8],
    verifier: V,
) -> Result<(), String> {
    let text = std::str::from_utf8(body)
        .map_err(|_| "refresh must be UTF-8")?
        .trim();
    if text != "refresh"
        && serde_json::from_str::<serde_json::Value>(text)
            .ok()
            .and_then(|v| v.get("refresh").and_then(|x| x.as_bool()))
            != Some(true)
    {
        return Err("refresh requires refresh or {\"refresh\":true}".into());
    }
    let lock_key = format!("locks/swaps/{wallet}/{id}");
    let lock_token = acquire_lock(host, &lock_key, 120_000)?;
    let result = (|| {
        let mut s = load(host, wallet, id)?;
        crate::accounts::revalidate(host, &s)?;
        if s.terminal() {
            return Ok(());
        }
        // Upstream keys its status by deposit address, so it answers about that
        // address whether or not this session ever funded it. Polling before an
        // origin transaction exists therefore lets an unrelated answer drive
        // this session's state machine, and the terminal settled states it maps
        // to would strand a swap the owner has not yet executed. Learn the hash
        // from the owned outbox entry when there is one, and otherwise leave
        // the session where confirm can still advance it.
        if s.origin_tx_hash.is_none() {
            if s.outbox_id.is_some() {
                inspect_outbox(host, &mut s)?;
                s = load(host, wallet, id)?;
            }
            if s.origin_tx_hash.is_none() {
                s.last_error = None;
                save(host, &s)?;
                return Ok(());
            }
        }
        let jwt = jwt(host)?;
        if let Some(hash) = s.origin_tx_hash.clone()
            && s.deposit_submit_state.as_deref() != Some("submitted")
        {
            s.deposit_submit_state = Some("submit_ambiguous".into());
            save(host, &s)?;
            match api::submit(
                host,
                jwt.as_ref(),
                &hash,
                s.quote.quote.deposit_address.as_deref().unwrap(),
            ) {
                Ok(raw) => {
                    host.put(&format!("swaps/{wallet}/{id}/submit.raw.json"), &raw, false)?;
                    s.deposit_submit_state = Some("submitted".into());
                    save(host, &s)?;
                }
                Err(e) => {
                    s.last_error = Some(crate::redaction::sanitize_message(&e));
                    save(host, &s)?;
                    return Err("deposit submit outcome is ambiguous; refresh may retry".into());
                }
            }
        }
        let (status, raw) = match api::status(
            host,
            jwt.as_ref(),
            s.quote.quote.deposit_address.as_deref().unwrap(),
        ) {
            Ok(value) => value,
            Err(e) => {
                s.last_error = Some(crate::redaction::sanitize_message(&e));
                save(host, &s)?;
                return Err(e);
            }
        };
        host.put(&format!("swaps/{wallet}/{id}/status.raw.json"), &raw, false)?;
        if status.correlation_id.len() > 256
            || status.status.is_empty()
            || status.status.len() > 64
            || status.updated_at.len() > 64
        {
            s.last_error = Some("status metadata exceeds public safety bounds".into());
            save(host, &s)?;
            return Err("status metadata exceeds public safety bounds".into());
        }
        let mut status_quote = match status
            .quote_response
            .into_verified_shape(&s.quote.correlation_id)
        {
            Ok(quote) => quote,
            Err(e) => {
                s.last_error = Some(e.clone());
                save(host, &s)?;
                return Err(e);
            }
        };
        if status_quote.quote_request.quote_waiting_time_ms.is_none() {
            status_quote.quote_request.quote_waiting_time_ms =
                s.quote.quote_request.quote_waiting_time_ms;
        }
        let hash = match verifier(&status_quote) {
            Ok(hash) => hash,
            Err(e) => {
                s.last_error = Some(crate::redaction::sanitize_message(&e));
                save(host, &s)?;
                return Err(format!("status quote: {e}"));
            }
        };
        if hash != s.quote_hash
            || status_quote.quote.deposit_address != s.quote.quote.deposit_address
            || status_quote.quote_request.recipient != s.quote.quote_request.recipient
            || status_quote.quote_request.refund_to != s.quote.quote_request.refund_to
        {
            s.last_error = Some("status response does not correlate to persisted quote".into());
            save(host, &s)?;
            return Err("status response does not correlate to persisted quote".into());
        }
        s.upstream_status = Some(status.status.clone());
        s.upstream_updated_at = Some(status.updated_at);
        s.swap_details = Some(render::sanitize_swap_details(&status.swap_details));
        s.last_error = None;
        let next = match status.status.as_str() {
            "SUCCESS" => "settled_success",
            "REFUNDED" => "settled_refunded",
            "FAILED" => "settled_failed",
            "INCOMPLETE_DEPOSIT" => "deposit_incomplete",
            "KNOWN_DEPOSIT_TX" => "known_deposit",
            "PROCESSING" => "processing",
            "PENDING_DEPOSIT" => "pending_deposit",
            _ => "upstream_unknown",
        };
        s.transition(host.now_ms(), next, "verified 1Click status response");
        save(host, &s)
    })();
    let release = host.delete_if(&lock_key, &lock_token);
    finish_locked(result, release)
}

pub fn abandon<H: Host>(host: &mut H, wallet: &str, id: &str) -> Result<(), String> {
    let lock_key = format!("locks/swaps/{wallet}/{id}");
    let lock_token = acquire_lock(host, &lock_key, 120_000)?;
    let result = (|| {
        let mut s = load(host, wallet, id)?;
        crate::accounts::revalidate(host, &s)?;
        if s.outbox_id.is_some()
            || matches!(
                s.state.as_str(),
                "deposit_broadcast_pending" | "deposit_sent"
            )
        {
            let (i, _, refused) = inspect_owned(host, &s)?;
            if !refused {
                return Err(
                    "cannot abandon while the Bloom outbox transaction is pending or was broadcast"
                        .into(),
                );
            }
            // Record the refusal first, as confirm and refresh would.
            if s.state != "deposit_failed" {
                record_inspection(host, &mut s, i, true);
            }
        }
        // The staging marker means an outbox entry may exist that this session
        // never recorded an ID for, so `outbox_id` being empty proves nothing.
        // Confirm already refuses to restage on this evidence; abandoning would
        // instead close the session as "abandoned before deposit" and leave
        // that entry orphaned behind a record saying it cannot exist.
        if s.staging_started || matches!(s.state.as_str(), "staging_started" | "staging_ambiguous")
        {
            return Err(
                "cannot abandon while a staged outbox entry may exist; reconcile the outbox first"
                    .into(),
            );
        }
        s.transition(host.now_ms(), "abandoned", "user abandoned before deposit");
        save(host, &s)
    })();
    let release = host.delete_if(&lock_key, &lock_token);
    finish_locked(result, release)
}

#[cfg(test)]
mod workflow_tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};
    use petal::sdk::{HttpRequest, HttpResponse, StagedTransaction};
    use std::{cell::RefCell, collections::BTreeMap, rc::Rc};

    const WALLET: &str = "0x1111111111111111111111111111111111111111";
    const DEPOSIT: &str = "0x2222222222222222222222222222222222222222";
    const JWT: &str = "test.jwt.must-never-appear";

    #[derive(Default)]
    struct Shared {
        store: BTreeMap<String, Vec<u8>>,
        last_quote: Option<QuoteResponse>,
        quote_request_json: Option<serde_json::Value>,
        stage_calls: usize,
        confirm_calls: usize,
        submit_calls: usize,
        quote_calls: usize,
        http_calls: usize,
        quote_authorized: Option<bool>,
        retired_account: bool,
        address_only_account: bool,
        missing_account_projection: bool,
        status_calls: usize,
        erc20: bool,
        stage_fails: bool,
        corrupt_signature: bool,
        response_insured: Option<bool>,
        response_amount_in_usd: Option<String>,
        response_fees: Option<(Option<String>, Option<String>)>,
        response_app_fees: Option<Vec<crate::api_types::AppFee>>,
        inspect_pending: bool,
        inspect_tx_hash: Option<String>,
        malformed_status: bool,
        inspect_denied: bool,
        address_changed: bool,
        missing_zero_address: bool,
        selected_wallet: Option<String>,
        selected_account: u32,
        confirm_fails: bool,
        confirm_error: Option<String>,
        approval_required: bool,
        wrong_outbox_sender: bool,
        staged_tx: Option<EvmTransaction>,
        outbox_location: Option<String>,
        /// What a `failed/` entry records: "deny", "cancel", or nothing (expiry sweep).
        failed_marker: Option<&'static str>,
        broadcast_attempted: bool,
        signing_unknown: bool,
        /// Makes reading `broadcast_attempted.json` fail with a non-NotFound error.
        marker_unreadable: bool,
    }

    #[derive(Clone)]
    struct MockHost(Rc<RefCell<Shared>>);

    fn test_key() -> SigningKey {
        SigningKey::from_bytes(&[7u8; 32])
    }
    fn test_verify(q: &QuoteResponse) -> Result<String, String> {
        let key = format!(
            "ed25519:{}",
            bs58::encode(test_key().verifying_key().as_bytes()).into_string()
        );
        quote_signature::verify_with_key(q, &key).map_err(|e| e.to_string())
    }

    /// A validly signed quote whose `amountInUsd` is whatever the venue chose
    /// to report, so a test can sign a value the policy should refuse.
    fn signed_quote(req: QuoteRequest, amount_in_usd: &str) -> QuoteResponse {
        let q = QuoteResponse {
            correlation_id: "mock-correlation".into(),
            timestamp: "2027-01-15T08:00:00Z".into(),
            signature: String::new(),
            quote_request: req.clone(),
            quote: crate::api_types::Quote {
                deposit_address: Some(DEPOSIT.into()),
                deposit_memo: None,
                chain_deposit_addresses: None,
                amount_in: req.amount.clone(),
                amount_in_formatted: "0.000000000000001".into(),
                amount_in_usd: amount_in_usd.into(),
                min_amount_in: req.amount.clone(),
                amount_out: "2000".into(),
                amount_out_formatted: "0.002".into(),
                amount_out_usd: "0.01".into(),
                min_amount_out: "1900".into(),
                deadline: Some(req.deadline.clone()),
                time_when_inactive: Some(req.deadline.clone()),
                time_estimate: 30,
                virtual_chain_recipient: None,
                virtual_chain_refund_recipient: None,
                custom_recipient_msg: None,
                refund_fee: Some("1".into()),
                withdraw_fee: Some("2".into()),
            },
        };
        resign(q)
    }

    /// Sign a quote as the venue would, after a test has changed a field.
    fn resign(mut q: QuoteResponse) -> QuoteResponse {
        let hash = quote_signature::quote_hash(&q).unwrap();
        q.signature = format!(
            "ed25519:{}",
            bs58::encode(test_key().sign(hash.as_bytes()).to_bytes()).into_string()
        );
        q
    }

    impl Host for MockHost {
        fn now_ms(&mut self) -> u64 {
            1_800_000_000_000
        }
        fn random(&mut self, len: usize) -> Result<Vec<u8>, String> {
            Ok(vec![9; len])
        }
        fn setting(&mut self, _: &str) -> Result<Option<String>, String> {
            Ok(Some("https://mock.invalid".into()))
        }
        fn http(&mut self, req: HttpRequest, _: usize) -> Result<HttpResponse, String> {
            self.0.borrow_mut().http_calls += 1;
            let path = url::Url::parse(&req.url).unwrap().path().to_string();
            let body = match (req.method.as_str(), path.as_str()) {
                ("GET", "/v0/tokens") => {
                    let contract = self
                        .0
                        .borrow()
                        .erc20
                        .then_some("0x3333333333333333333333333333333333333333");
                    serde_json::to_vec(&vec![serde_json::json!({"assetId":"nep141:eth.omft.near","decimals":18,"blockchain":"eth","symbol":"ETH","price":1000.0,"priceUpdatedAt":"2027-01-15T08:00:00Z","contractAddress":contract})]).unwrap()
                }
                ("POST", "/v0/quote") => {
                    self.0.borrow_mut().quote_calls += 1;
                    let sent = req
                        .headers
                        .iter()
                        .find(|(k, _)| k == "authorization")
                        .map(|(_, v)| v.clone());
                    // Either the partner credential, or no header at all: a
                    // malformed one must never reach the venue.
                    assert!(
                        sent.is_none() || sent.as_deref() == Some(&format!("Bearer {JWT}")),
                        "unexpected authorization header: {sent:?}"
                    );
                    self.0.borrow_mut().quote_authorized = Some(sent.is_some());
                    let request_json: serde_json::Value =
                        serde_json::from_slice(&req.body).unwrap();
                    self.0.borrow_mut().quote_request_json = Some(request_json.clone());
                    let request: QuoteRequest = serde_json::from_value(request_json).unwrap();
                    let reported_usd = self.0.borrow().response_amount_in_usd.clone();
                    let mut quote =
                        signed_quote(request, reported_usd.as_deref().unwrap_or("0.01"));
                    if let Some((refund, withdraw)) = self.0.borrow().response_fees.clone() {
                        quote.quote.refund_fee = refund;
                        quote.quote.withdraw_fee = withdraw;
                        quote = resign(quote);
                    }
                    quote.quote_request.insured = self.0.borrow().response_insured;
                    quote.quote_request.app_fees = self.0.borrow().response_app_fees.clone();
                    if self.0.borrow().corrupt_signature {
                        quote.signature = "ed25519:1".into();
                    }
                    self.0.borrow_mut().last_quote = Some(quote.clone());
                    serde_json::to_vec(&quote).unwrap()
                }
                ("POST", "/v0/deposit/submit") => {
                    self.0.borrow_mut().submit_calls += 1;
                    b"{}".to_vec()
                }
                ("GET", "/v0/status") => {
                    self.0.borrow_mut().status_calls += 1;
                    if self.0.borrow().malformed_status {
                        return Ok(HttpResponse {
                            status: 200,
                            headers: vec![],
                            body: br#"{"message":"deposit not known yet"}"#.to_vec(),
                        });
                    }
                    let q = self.0.borrow().last_quote.clone().unwrap();
                    let mut status_quote = serde_json::to_value(&q).unwrap();
                    let status_quote = status_quote.as_object_mut().unwrap();
                    status_quote.remove("correlationId");
                    let status_request = status_quote
                        .get_mut("quoteRequest")
                        .unwrap()
                        .as_object_mut()
                        .unwrap();
                    status_request.remove("quoteWaitingTimeMs");
                    status_request.remove("insured");
                    status_request.insert("appFees".into(), serde_json::json!([]));
                    serde_json::to_vec(&serde_json::json!({"correlationId":"independent-status-response-id","quoteResponse":status_quote,"status":"SUCCESS","updatedAt":"2027-01-15T08:01:00Z","swapDetails":{"intentHashes":["intent"],"nearTxHashes":["near"],"originChainTxHashes":[],"destinationChainTxHashes":[],"unknownSecret":"must-not-persist"}})).unwrap()
                }
                _ => return Err(format!("unexpected HTTP {} {}", req.method, path)),
            };
            Ok(HttpResponse {
                status: 200,
                headers: vec![],
                body,
            })
        }
        fn get(&mut self, key: &str, _: usize) -> Result<Option<Vec<u8>>, String> {
            Ok(self.0.borrow().store.get(key).cloned())
        }
        fn get_secret(&mut self, key: &str, _: usize) -> Result<Option<Vec<u8>>, String> {
            Ok(self.0.borrow().store.get(key).cloned())
        }
        fn list(&mut self, prefix: &str, _: usize) -> Result<Vec<String>, String> {
            Ok(self
                .0
                .borrow()
                .store
                .keys()
                .filter(|k| k.starts_with(prefix))
                .cloned()
                .collect())
        }
        fn put(&mut self, key: &str, value: &[u8], _: bool) -> Result<(), String> {
            self.0.borrow_mut().store.insert(key.into(), value.into());
            Ok(())
        }
        fn put_new(&mut self, key: &str, value: &[u8], _: bool) -> Result<(), String> {
            let mut s = self.0.borrow_mut();
            if s.store.contains_key(key) {
                return Err("already exists".into());
            }
            s.store.insert(key.into(), value.into());
            Ok(())
        }
        fn delete_if(&mut self, key: &str, expected: &[u8]) -> Result<(), String> {
            let mut s = self.0.borrow_mut();
            if s.store.get(key).is_some_and(|v| v == expected) {
                s.store.remove(key);
            }
            Ok(())
        }
        fn vfs_read(&mut self, path: &str, _: usize) -> Result<Vec<u8>, String> {
            let wallet = self
                .0
                .borrow()
                .selected_wallet
                .clone()
                .unwrap_or_else(|| "alice".into());
            let account = self.0.borrow().selected_account;
            if path.ends_with("/failed/outbox-1/broadcast_attempted.json")
                && self.0.borrow().marker_unreadable
            {
                return Err("backend error".into());
            }
            if path == format!("wallets/{wallet}/{account}/account.json") {
                let shared = self.0.borrow();
                if shared.missing_account_projection {
                    return Err("numbered account projection missing".into());
                }
                let key_ref = if shared.address_only_account {
                    serde_json::Value::Null
                } else {
                    serde_json::json!({
                        "backend":"local", "backend_instance":"fixture",
                        "locator":format!("wallet/{wallet}/account/{account}"),
                        "key_spec":"secp256k1", "public_key_fingerprint":"11".repeat(32),
                        "derivation":null
                    })
                };
                Ok(serde_json::to_vec(&serde_json::json!({
                    "schema":"bloom.account.v1", "wallet":wallet, "number":account,
                    "freshness":"fresh", "evm":{
                        "state":if shared.retired_account { "retired" } else { "active" },
                        "address":WALLET, "public_key_fingerprint":"11".repeat(32),
                        "path":format!("m/44'/60'/0'/0/{account}"), "key_ref":key_ref
                    }, "solana":{"state":"missing"}
                }))
                .unwrap())
            } else if path == format!("wallets/{wallet}/{account}/chains/ethereum/balance.raw") {
                Ok(b"18446744073709551615\n".to_vec())
            } else if path
                == format!(
                    "wallets/{wallet}/{account}/chains/ethereum/outbox/{}/outbox-1/intent.json",
                    self.0
                        .borrow()
                        .outbox_location
                        .as_deref()
                        .unwrap_or("pending")
                )
            {
                let shared = self.0.borrow();
                let tx = shared.staged_tx.as_ref().ok_or("no staged transaction")?;
                let outcome = if shared.failed_marker == Some("deny") {
                    "deny"
                } else {
                    "pass"
                };
                let status = if shared.failed_marker == Some("cancel") {
                    "cancelled"
                } else {
                    "pending"
                };
                Ok(serde_json::to_vec(&serde_json::json!({"id":"outbox-1","wallet":wallet,"chain":"ethereum","chain_id":1,"from":if shared.wrong_outbox_sender { DEPOSIT } else { WALLET },"to":tx.to,"value_wei":tx.value_wei,"data_hex":tx.data_hex,"status":status,"policy_checks":[{"rule":"allowlists.recipients","outcome":outcome,"message":""}]})).unwrap())
            } else if path
                == format!(
                    "wallets/{wallet}/{account}/chains/ethereum/outbox/failed/outbox-1/broadcast_attempted.json"
                )
                && self.0.borrow().broadcast_attempted
            {
                Ok(br#"{"tx_hash":"0xabc"}"#.to_vec())
            } else if path == format!("wallets/{wallet}/{account}/address.evm") {
                if self.0.borrow().missing_zero_address {
                    return Err("account zero address missing".into());
                }
                Ok(if self.0.borrow().address_changed {
                    DEPOSIT
                } else {
                    WALLET
                }
                .as_bytes()
                .into())
            } else if path == format!("wallets/{wallet}/address") {
                // A legacy address exists, but account-0 reads must not fall back to it.
                Ok(WALLET.as_bytes().to_vec())
            } else if path.ends_with("/kind") {
                Ok(b"passkey".into())
            } else {
                Err("not found".into())
            }
        }
        fn chain_read(&mut self, _: &str, method: &str, params: &str) -> Result<String, String> {
            Ok(match method {
                "eth_chainId" => r#""0x1""#,

                "eth_getCode" => r#""0x6000""#,
                "eth_call" if params.contains("313ce567") => r#""0x12""#,
                "eth_call" => r#""0xffffffffffffffff""#,
                _ => return Err("unexpected RPC".into()),
            }
            .into())
        }
        fn tx_stage(&mut self, tx: &EvmTransaction) -> Result<StagedTransaction, String> {
            let mut s = self.0.borrow_mut();
            s.stage_calls += 1;
            s.staged_tx = Some(tx.clone());
            if s.stage_fails {
                return Err("backend timeout".into());
            }
            if s.erc20 {
                assert_eq!(tx.to, "0x3333333333333333333333333333333333333333");
                assert!(tx.data_hex.starts_with("0xa9059cbb"));
            } else {
                assert_eq!(tx.to, DEPOSIT);
            }
            Ok(StagedTransaction {
                outbox_id: "outbox-1".into(),
                plan_md: "# Bloom outbox plan".into(),
                approval: None,
            })
        }
        fn tx_confirm(
            &mut self,
            _: &str,
            _: &str,
            id: &str,
            _: bool,
        ) -> Result<StagedTransaction, String> {
            assert_eq!(id, "outbox-1");
            self.0.borrow_mut().confirm_calls += 1;
            if let Some(err) = self.0.borrow().confirm_error.clone() {
                return Err(err);
            }
            if self.0.borrow().confirm_fails {
                return Err("broadcast response lost".into());
            }
            Ok(StagedTransaction {
                outbox_id: id.into(),
                plan_md: "# Bloom outbox plan confirmed".into(),
                approval: self
                    .0
                    .borrow()
                    .approval_required
                    .then(|| petal::sdk::OutboxApproval {
                        action_id: "broker-approval".into(),
                        expires_ms: 1_800_000_100_000,
                    }),
            })
        }
        fn tx_inspect(&mut self, _: &str, _: &str, id: &str) -> Result<OutboxInspection, String> {
            if self.0.borrow().inspect_denied {
                return Err("denied".into());
            }
            let shared = self.0.borrow();
            if shared.inspect_pending {
                // Bloom 0.4.2 reports every entry in failed/ as failed,
                // cancelled, or signing_unknown.
                let state = if shared.signing_unknown {
                    "signing_unknown"
                } else {
                    match (shared.outbox_location.as_deref(), shared.failed_marker) {
                        (Some("failed"), Some("cancel")) => "cancelled",
                        (Some("failed"), _) => "failed",
                        _ => "pending",
                    }
                };
                return Ok(OutboxInspection {
                    outbox_id: id.into(),
                    state: state.into(),
                    tx_hash: shared.inspect_tx_hash.clone(),
                    receipt_json: None,
                });
            }
            Ok(OutboxInspection {
                outbox_id: id.into(),
                state: "sent".into(),
                tx_hash: Some("0xabc".into()),
                receipt_json: Some("{}".into()),
            })
        }
    }

    #[test]
    fn persistent_secret_and_restart_safe_end_to_end_workflow() {
        let shared = Rc::new(RefCell::new(Shared::default()));
        let mut host = MockHost(shared.clone());
        write_api_key(&mut host, JWT.as_bytes()).unwrap();
        drop(host);
        let mut restarted = MockHost(shared.clone());
        assert!(credential_status(&mut restarted).unwrap().configured);
        let request = serde_json::json!({"session_id":"test-e2e-session","swap_type":"EXACT_INPUT","origin_asset":"nep141:eth.omft.near","destination_asset":"nep141:sol.omft.near","amount":"1000","recipient":WALLET,"deadline_seconds":900});
        let id = create_with_verifier(
            &mut restarted,
            "alice",
            &serde_json::to_vec(&request).unwrap(),
            test_verify,
        )
        .unwrap();
        assert_eq!(load(&mut restarted, "alice", &id).unwrap().state, "quoted");
        drop(restarted);
        let mut restarted = MockHost(shared.clone());
        confirm_with_verifier(&mut restarted, "alice", &id, b"confirm", test_verify).unwrap();
        assert_eq!(
            load(&mut restarted, "alice", &id).unwrap().state,
            "prepared"
        );
        drop(restarted);
        let mut restarted = MockHost(shared.clone());
        confirm_with_verifier(&mut restarted, "alice", &id, b"confirm", test_verify).unwrap();
        assert_eq!(load(&mut restarted, "alice", &id).unwrap().state, "staged");
        drop(restarted);
        let mut restarted = MockHost(shared.clone());
        confirm_with_verifier(&mut restarted, "alice", &id, b"confirm", test_verify).unwrap();
        assert_eq!(
            load(&mut restarted, "alice", &id).unwrap().state,
            "deposit_broadcast_pending"
        );
        refresh_with_verifier(&mut restarted, "alice", &id, b"refresh", test_verify).unwrap();
        let session = load(&mut restarted, "alice", &id).unwrap();
        assert_eq!(session.state, "settled_success");
        assert_eq!(session.origin_tx_hash.as_deref(), Some("0xabc"));
        assert_eq!(session.outbox_receipt, Some(serde_json::json!({})));
        assert!(
            !session
                .swap_details
                .as_ref()
                .unwrap()
                .to_string()
                .contains("unknownSecret")
        );
        let shared = shared.borrow();
        assert_eq!(shared.stage_calls, 1);
        assert_eq!(shared.confirm_calls, 1);
        assert_eq!(shared.submit_calls, 1);
        let request = shared
            .quote_request_json
            .as_ref()
            .unwrap()
            .as_object()
            .unwrap();
        for prohibited in [
            "insured",
            "confidentiality",
            "connectedWallets",
            "sessionId",
            "virtualChainRecipient",
            "virtualChainRefundRecipient",
            "customRecipientMsg",
            "referral",
            "rebates",
            "appFees",
        ] {
            assert!(
                !request.contains_key(prohibited),
                "sent prohibited field {prohibited}"
            );
        }
        let public = serde_json::json!({
            "id": session.id,
            "wallet": session.wallet,
            "state": session.state,
            "updated_ms": session.updated_ms,
            "quote_verified": session.quote_verified,
            "outbox_id": session.outbox_id,
            "outbox_state": session.outbox_state,
            "origin_tx_hash": session.origin_tx_hash,
            "upstream_status": session.upstream_status,
            "last_error": session.last_error,
            "history": session.history,
        })
        .to_string();
        assert!(!public.contains(JWT));
        assert!(!public.to_ascii_lowercase().contains("authorization"));
    }

    #[test]
    fn accepts_upstream_insured_false_but_rejects_true() {
        let request = serde_json::json!({"session_id":"test-insured-session","swap_type":"EXACT_INPUT","origin_asset":"nep141:eth.omft.near","destination_asset":"nep141:sol.omft.near","amount":"1000","recipient":WALLET,"deadline_seconds":900});

        for (insured, succeeds) in [(false, true), (true, false)] {
            let shared = Rc::new(RefCell::new(Shared {
                response_insured: Some(insured),
                ..Shared::default()
            }));
            let mut host = MockHost(shared);
            write_api_key(&mut host, JWT.as_bytes()).unwrap();
            let result = create_with_verifier(
                &mut host,
                "alice",
                &serde_json::to_vec(&request).unwrap(),
                test_verify,
            );
            assert_eq!(result.is_ok(), succeeds);
            if let Err(error) = result {
                assert!(error.contains("unsupported execution metadata"));
            }
        }
    }

    #[test]
    fn bounded_unassociated_upstream_fee_is_verified_and_quoted_without_staging() {
        let shared = Rc::new(RefCell::new(Shared {
            response_app_fees: Some(vec![crate::api_types::AppFee {
                recipient: "5880ad2b362620fadf759cbceb1cd5737ce8c6ed7fb8e9942881e6731f9247dd"
                    .into(),
                fee: 20,
                limit_order_id: None,
            }]),
            ..Shared::default()
        }));
        let mut host = MockHost(shared.clone());
        write_api_key(&mut host, JWT.as_bytes()).unwrap();
        let request = serde_json::json!({"session_id":"test-limit-order-fee","swap_type":"EXACT_INPUT","origin_asset":"nep141:eth.omft.near","destination_asset":"nep141:sol.omft.near","amount":"1000","recipient":WALLET,"deadline_seconds":900});

        let id = create_with_verifier(
            &mut host,
            "alice",
            &serde_json::to_vec(&request).unwrap(),
            test_verify,
        )
        .unwrap();
        assert_eq!(load(&mut host, "alice", &id).unwrap().state, "quoted");
        let shared = shared.borrow();
        assert_eq!(shared.quote_calls, 1);
        assert_eq!(shared.stage_calls, 0);
        assert_eq!(shared.confirm_calls, 0);
        assert_eq!(shared.submit_calls, 0);
        assert!(
            shared
                .store
                .contains_key("swaps/alice/test-limit-order-fee/quote.raw.json")
        );
    }

    #[test]
    fn upstream_fee_policy_rejects_limit_order_multiple_and_over_cap_fees() {
        let fee = |bps, limit_order_id| crate::api_types::AppFee {
            recipient: "upstream-recipient".into(),
            fee: bps,
            limit_order_id,
        };
        assert!(allowed_upstream_app_fees(Some(&vec![fee(40, None)])));
        assert!(!allowed_upstream_app_fees(Some(&vec![fee(41, None)])));
        assert!(!allowed_upstream_app_fees(Some(&vec![fee(
            20,
            Some("limit-order".into()),
        )])));
        assert!(!allowed_upstream_app_fees(Some(&vec![
            fee(20, None),
            fee(20, None)
        ])));
    }

    #[test]
    fn upstream_fee_policy_rejects_unrenderable_recipients() {
        let fee = |recipient: String| crate::api_types::AppFee {
            recipient,
            fee: 20,
            limit_order_id: None,
        };
        assert!(allowed_upstream_app_fees(Some(&vec![fee(
            "protocol-fee.near".into()
        )])));
        assert!(!allowed_upstream_app_fees(Some(&vec![fee(
            "x`\n- forged: field".into()
        )])));
        assert!(!allowed_upstream_app_fees(Some(&vec![fee("x".repeat(65))])));
    }

    #[test]
    fn confirm_and_refresh_require_the_whole_session_lock() {
        let shared = Rc::new(RefCell::new(Shared::default()));
        let mut host = MockHost(shared.clone());
        write_api_key(&mut host, JWT.as_bytes()).unwrap();
        let body = serde_json::to_vec(&serde_json::json!({
            "session_id":"test-session-lock",
            "swap_type":"EXACT_INPUT",
            "origin_asset":"nep141:eth.omft.near",
            "destination_asset":"dest",
            "amount":"1000",
            "recipient":WALLET,
            "deadline_seconds":900
        }))
        .unwrap();
        let id = create_with_verifier(&mut host, "alice", &body, test_verify).unwrap();
        confirm_with_verifier(&mut host, "alice", &id, b"confirm", test_verify).unwrap();
        let lock_key = format!("locks/swaps/alice/{id}");
        shared.borrow_mut().store.insert(
            lock_key,
            br#"{"owner":"concurrent-route","expires_ms":1800000120000}"#.to_vec(),
        );

        assert!(confirm_with_verifier(&mut host, "alice", &id, b"confirm", test_verify).is_err());
        assert!(refresh_with_verifier(&mut host, "alice", &id, b"refresh", test_verify).is_err());
        assert_eq!(load(&mut host, "alice", &id).unwrap().state, "prepared");
        let shared = shared.borrow();
        assert_eq!(shared.stage_calls, 0);
        assert_eq!(shared.status_calls, 0);
    }

    fn swap_body(session: &str, recipient: &str) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "session_id": session,
            "swap_type": "EXACT_INPUT",
            "origin_asset": "nep141:eth.omft.near",
            "destination_asset": "dest",
            "amount": "1000",
            "recipient": recipient,
            "deadline_seconds": 900
        }))
        .unwrap()
    }

    #[test]
    fn a_wallet_without_a_credential_still_swaps_unauthenticated() {
        // 1Click serves unauthenticated callers at a higher platform fee, so a
        // missing key is a cost, not a gate. The session records which path it
        // took so the owner sees it before approving.
        let shared = Rc::new(RefCell::new(Shared::default()));
        let mut host = MockHost(shared.clone());
        let id = create_with_verifier(
            &mut host,
            "alice",
            &swap_body("no-credential", WALLET),
            test_verify,
        )
        .unwrap();
        assert_eq!(shared.borrow().quote_calls, 1);
        assert_eq!(shared.borrow().quote_authorized, Some(false));
        let session = load(&mut host, "alice", &id).unwrap();
        assert_eq!(session.quote_authenticated, Some(false));
    }

    #[test]
    fn a_configured_credential_is_still_sent() {
        let shared = Rc::new(RefCell::new(Shared::default()));
        let mut host = MockHost(shared.clone());
        write_api_key(&mut host, JWT.as_bytes()).unwrap();
        let id = create_with_verifier(
            &mut host,
            "alice",
            &swap_body("with-credential", WALLET),
            test_verify,
        )
        .unwrap();
        assert_eq!(shared.borrow().quote_authorized, Some(true));
        let session = load(&mut host, "alice", &id).unwrap();
        assert_eq!(session.quote_authenticated, Some(true));
    }

    #[test]
    fn venue_policy_refuses_a_foreign_recipient_before_quoting() {
        let shared = Rc::new(RefCell::new(Shared::default()));
        let mut host = MockHost(shared.clone());
        write_api_key(&mut host, JWT.as_bytes()).unwrap();
        let elsewhere = "0x9999999999999999999999999999999999999999";
        let error = create_with_verifier(
            &mut host,
            "alice",
            &swap_body("foreign-recipient", elsewhere),
            test_verify,
        )
        .unwrap_err();
        assert!(error.contains("recipients.allowed"), "{error}");
        // Nothing was asked of the venue, so a refused swap costs no quote.
        assert_eq!(shared.borrow().quote_calls, 0);
    }

    #[test]
    fn a_wallet_can_allow_its_custodians_address() {
        let shared = Rc::new(RefCell::new(Shared::default()));
        let mut host = MockHost(shared.clone());
        write_api_key(&mut host, JWT.as_bytes()).unwrap();
        let treasury = "0x9999999999999999999999999999999999999999";
        crate::policy::write(
            &mut host,
            "alice",
            format!("[recipients]\nallowed = [\"{treasury}\"]\n").as_bytes(),
        )
        .unwrap();
        let id = create_with_verifier(
            &mut host,
            "alice",
            &swap_body("custodian-recipient", treasury),
            test_verify,
        )
        .unwrap();
        let session = load(&mut host, "alice", &id).unwrap();
        assert_eq!(session.quote.quote_request.recipient, treasury);
        let checks = session.policy_checks.expect("checks are stored");
        assert!(crate::policy::deny_reason(&checks).is_none());
        // The wallet's own address is no longer allowed, because the class was
        // replaced rather than added to.
        assert!(
            create_with_verifier(
                &mut host,
                "alice",
                &swap_body("self-recipient", WALLET),
                test_verify
            )
            .unwrap_err()
            .contains("recipients.allowed")
        );
    }

    #[test]
    fn a_policy_tightened_after_quoting_stops_the_confirm() {
        let shared = Rc::new(RefCell::new(Shared::default()));
        let mut host = MockHost(shared.clone());
        write_api_key(&mut host, JWT.as_bytes()).unwrap();
        let id = create_with_verifier(
            &mut host,
            "alice",
            &swap_body("tightened-session", WALLET),
            test_verify,
        )
        .unwrap();
        crate::policy::write(&mut host, "alice", b"[venue]\nenabled = false\n").unwrap();
        let error =
            confirm_with_verifier(&mut host, "alice", &id, b"confirm", test_verify).unwrap_err();
        assert!(error.contains("venue.enabled"), "{error}");
        assert_eq!(load(&mut host, "alice", &id).unwrap().state, "quoted");
        assert_eq!(shared.borrow().stage_calls, 0);
    }

    #[test]
    fn a_spend_cap_refuses_a_swap_the_venue_values_above_it() {
        let shared = Rc::new(RefCell::new(Shared::default()));
        let mut host = MockHost(shared.clone());
        write_api_key(&mut host, JWT.as_bytes()).unwrap();
        // The mock quote values the input at 0.01 USD.
        crate::policy::write(&mut host, "alice", b"[limits]\nmax_input_usd = \"0.005\"\n").unwrap();
        let error = create_with_verifier(
            &mut host,
            "alice",
            &swap_body("capped-session", WALLET),
            test_verify,
        )
        .unwrap_err();
        assert!(error.contains("limits.input_usd"), "{error}");
        // A cap above the quote lets the same swap through.
        crate::policy::write(&mut host, "alice", b"[limits]\nmax_input_usd = \"1\"\n").unwrap();
        create_with_verifier(
            &mut host,
            "alice",
            &swap_body("uncapped-session", WALLET),
            test_verify,
        )
        .unwrap();
    }

    #[test]
    fn a_confirm_denied_by_a_tightened_policy_records_the_denial() {
        // The stored checks are the record of why a confirm was refused.
        // Returning the denial without saving would leave policy_check.json
        // and the plan showing the passing result from the quote.
        let shared = Rc::new(RefCell::new(Shared::default()));
        let mut host = MockHost(shared.clone());
        write_api_key(&mut host, JWT.as_bytes()).unwrap();
        let id = create_with_verifier(
            &mut host,
            "alice",
            &swap_body("tightened-session", WALLET),
            test_verify,
        )
        .unwrap();
        let quoted = load(&mut host, "alice", &id).unwrap();
        assert!(
            crate::policy::deny_reason(quoted.policy_checks.as_ref().unwrap()).is_none(),
            "the quote should have passed"
        );

        crate::policy::write(&mut host, "alice", b"[limits]\nmax_input_usd = \"0.005\"\n").unwrap();
        let error =
            confirm_with_verifier(&mut host, "alice", &id, b"confirm", test_verify).unwrap_err();
        assert!(error.contains("limits.input_usd"), "{error}");

        let denied = load(&mut host, "alice", &id).unwrap();
        let checks = denied.policy_checks.as_ref().expect("checks persisted");
        assert!(
            crate::policy::deny_reason(checks).is_some_and(|r| r.contains("limits.input_usd")),
            "{checks:?}"
        );
    }

    #[test]
    fn an_oversized_amount_or_body_is_refused_before_any_venue_request() {
        let shared = Rc::new(RefCell::new(Shared::default()));
        let mut host = MockHost(shared.clone());
        write_api_key(&mut host, JWT.as_bytes()).unwrap();

        // 79 digits is past uint256, and so is the largest 78-digit string.
        for amount in ["1".repeat(79), "9".repeat(78), "1".repeat(1_000_000)] {
            let body = serde_json::to_vec(&serde_json::json!({"session_id":"overlong-amount-01","swap_type":"EXACT_INPUT","origin_asset":"nep141:eth.omft.near","destination_asset":"dest","amount":amount,"recipient":WALLET})).unwrap();
            if body.len() > crate::input::MAX_SWAP_REQUEST_BYTES {
                let error =
                    create_with_verifier(&mut host, "alice", &body, test_verify).unwrap_err();
                assert!(error.contains("the limit is"), "{error}");
            } else {
                let error =
                    create_with_verifier(&mut host, "alice", &body, test_verify).unwrap_err();
                assert!(error.contains("positive canonical integer"), "{error}");
            }
        }
        assert_eq!(shared.borrow().http_calls, 0, "no token or quote request");
        assert!(
            !shared
                .borrow()
                .store
                .keys()
                .any(|k| k.contains("overlong-amount-01")),
            "nothing persisted"
        );
    }

    #[test]
    fn a_signed_quote_with_an_unreadable_usd_value_is_refused_even_without_a_cap() {
        // The quote is validly signed, so the signature check cannot be what
        // stops it, and the wallet sets no USD cap. The value is stored and
        // shown to the owner, so an unreadable one must still end the swap.
        for reported in ["1e999", "-5", "lots", "5."] {
            let shared = Rc::new(RefCell::new(Shared {
                response_amount_in_usd: Some(reported.into()),
                ..Shared::default()
            }));
            let mut host = MockHost(shared.clone());
            write_api_key(&mut host, JWT.as_bytes()).unwrap();
            crate::policy::write(&mut host, "alice", b"[limits]\nmax_slippage_bps = 100\n")
                .unwrap();
            assert!(
                crate::policy::load(&mut host, "alice")
                    .unwrap()
                    .limits
                    .max_input_usd
                    .is_none()
            );

            let error = create_with_verifier(
                &mut host,
                "alice",
                &swap_body("unreadable-usd-value", WALLET),
                test_verify,
            )
            .unwrap_err();
            assert!(error.contains("limits.input_usd"), "{reported}: {error}");
            assert_eq!(shared.borrow().quote_calls, 1, "the quote was requested");
            assert_eq!(shared.borrow().stage_calls, 0, "nothing was staged");
            let quoted = load(&mut host, "alice", "unreadable-usd-value")
                .map(|session| session.state == "quoted")
                .unwrap_or(false);
            assert!(!quoted, "{reported}: no quoted session may exist");
        }
    }

    #[test]
    fn a_signed_quote_with_an_unreadable_fee_is_refused_and_zero_or_absent_fees_pass() {
        let attempt = |refund: Option<&str>, withdraw: Option<&str>| {
            let shared = Rc::new(RefCell::new(Shared {
                response_fees: Some((refund.map(str::to_owned), withdraw.map(str::to_owned))),
                ..Shared::default()
            }));
            let mut host = MockHost(shared.clone());
            write_api_key(&mut host, JWT.as_bytes()).unwrap();
            let result = create_with_verifier(
                &mut host,
                "alice",
                &swap_body("fee-validation-1", WALLET),
                test_verify,
            );
            let staged = shared.borrow().stage_calls;
            (result, staged)
        };
        let overlong = "1".repeat(79);
        for bad in ["1e999", "-5", "lots", "1.5", "007", " 5", overlong.as_str()] {
            let (result, staged) = attempt(Some(bad), Some("2"));
            let error = result.unwrap_err();
            assert!(error.contains("refundFee"), "{bad}: {error}");
            assert_eq!(staged, 0);
            let (result, _) = attempt(Some("1"), Some(bad));
            assert!(result.unwrap_err().contains("withdrawFee"), "{bad}");
        }
        // A free withdrawal or refund is a real quote, and a venue may omit
        // either fee entirely.
        for (refund, withdraw) in [
            (Some("0"), Some("0")),
            (None, None),
            (Some("1200000000000"), Some("5300")),
        ] {
            let (result, _) = attempt(refund, withdraw);
            assert!(result.is_ok(), "{refund:?}/{withdraw:?}: {result:?}");
        }
    }

    #[test]
    fn a_damaged_policy_file_fails_closed() {
        let shared = Rc::new(RefCell::new(Shared::default()));
        let mut host = MockHost(shared.clone());
        write_api_key(&mut host, JWT.as_bytes()).unwrap();
        shared.borrow_mut().store.insert(
            crate::policy::venue_policy_key("alice"),
            b"[limits]\nmax_slippage_bps = \"lots\"\n".to_vec(),
        );
        let error = create_with_verifier(
            &mut host,
            "alice",
            &swap_body("damaged-policy", WALLET),
            test_verify,
        )
        .unwrap_err();
        assert!(error.contains("venue.toml is invalid"), "{error}");
        assert_eq!(shared.borrow().quote_calls, 0);
    }

    #[test]
    fn erc20_workflow_prepares_transfer_to_validated_contract() {
        let shared = Rc::new(RefCell::new(Shared {
            erc20: true,
            ..Shared::default()
        }));
        let mut host = MockHost(shared);
        write_api_key(&mut host, JWT.as_bytes()).unwrap();
        let body=serde_json::to_vec(&serde_json::json!({"session_id":"test-erc20-session","swap_type":"EXACT_INPUT","origin_asset":"nep141:eth.omft.near","destination_asset":"dest","amount":"1000","recipient":WALLET,"deadline_seconds":900})).unwrap();
        let id = create_with_verifier(&mut host, "alice", &body, test_verify).unwrap();
        confirm_with_verifier(&mut host, "alice", &id, b"confirm", test_verify).unwrap();
        let tx = load(&mut host, "alice", &id)
            .unwrap()
            .prepared_transaction
            .unwrap();
        assert_eq!(tx.to, "0x3333333333333333333333333333333333333333");
        assert_eq!(tx.value_wei, "0");
        assert!(tx.data_hex.starts_with("0xa9059cbb"));
    }

    #[test]
    fn ambiguous_stage_is_durable_and_never_retried() {
        let shared = Rc::new(RefCell::new(Shared {
            stage_fails: true,
            ..Shared::default()
        }));
        let mut host = MockHost(shared.clone());
        write_api_key(&mut host, JWT.as_bytes()).unwrap();
        let body=serde_json::to_vec(&serde_json::json!({"session_id":"test-ambiguous-session","swap_type":"EXACT_INPUT","origin_asset":"nep141:eth.omft.near","destination_asset":"dest","amount":"1000","recipient":WALLET,"deadline_seconds":900})).unwrap();
        let id = create_with_verifier(&mut host, "alice", &body, test_verify).unwrap();
        confirm_with_verifier(&mut host, "alice", &id, b"confirm", test_verify).unwrap();
        assert!(confirm_with_verifier(&mut host, "alice", &id, b"confirm", test_verify).is_err());
        assert_eq!(
            load(&mut host, "alice", &id).unwrap().state,
            "staging_ambiguous"
        );
        assert!(confirm_with_verifier(&mut host, "alice", &id, b"confirm", test_verify).is_err());
        assert_eq!(shared.borrow().stage_calls, 1);
    }

    #[test]
    fn quote_failure_is_persisted_without_the_credential() {
        let shared = Rc::new(RefCell::new(Shared {
            corrupt_signature: true,
            ..Shared::default()
        }));
        let mut host = MockHost(shared);
        write_api_key(&mut host, JWT.as_bytes()).unwrap();
        let body=serde_json::to_vec(&serde_json::json!({"session_id":"test-failure-session","swap_type":"EXACT_INPUT","origin_asset":"nep141:eth.omft.near","destination_asset":"dest","amount":"1000","recipient":WALLET,"deadline_seconds":900})).unwrap();
        assert!(create_with_verifier(&mut host, "alice", &body, test_verify).is_err());
        let id = "test-failure-session";
        let raw = host
            .get(&session::failure_key("alice", id), 65536)
            .unwrap()
            .unwrap();
        let text = String::from_utf8(raw).unwrap();
        assert!(text.contains("quote_failed"));
        assert!(!text.contains(JWT));
    }

    #[test]
    fn caller_session_id_is_reserved_before_quote_side_effects() {
        let shared = Rc::new(RefCell::new(Shared::default()));
        let mut host = MockHost(shared.clone());
        write_api_key(&mut host, JWT.as_bytes()).unwrap();
        let body=serde_json::to_vec(&serde_json::json!({"session_id":"caller-known-session","swap_type":"EXACT_INPUT","origin_asset":"nep141:eth.omft.near","destination_asset":"dest","amount":"1000","recipient":WALLET,"deadline_seconds":900})).unwrap();
        assert_eq!(
            create_with_verifier(&mut host, "alice", &body, test_verify).unwrap(),
            "caller-known-session"
        );
        let error = create_with_verifier(&mut host, "alice", &body, test_verify).unwrap_err();
        assert!(error.contains("session_id already exists"));
        assert_eq!(shared.borrow().quote_calls, 1);
    }

    #[test]
    fn refresh_does_not_poll_upstream_before_outbox_has_a_hash() {
        let shared = Rc::new(RefCell::new(Shared {
            inspect_pending: true,
            ..Shared::default()
        }));
        let mut host = MockHost(shared.clone());
        write_api_key(&mut host, JWT.as_bytes()).unwrap();
        let body=serde_json::to_vec(&serde_json::json!({"session_id":"pending-outbox-session","swap_type":"EXACT_INPUT","origin_asset":"nep141:eth.omft.near","destination_asset":"dest","amount":"1000","recipient":WALLET,"deadline_seconds":900})).unwrap();
        let id = create_with_verifier(&mut host, "alice", &body, test_verify).unwrap();
        confirm_with_verifier(&mut host, "alice", &id, b"confirm", test_verify).unwrap();
        confirm_with_verifier(&mut host, "alice", &id, b"confirm", test_verify).unwrap();
        refresh_with_verifier(&mut host, "alice", &id, b"refresh", test_verify).unwrap();
        let session = load(&mut host, "alice", &id).unwrap();
        assert_eq!(session.state, "staged");
        assert_eq!(session.outbox_state.as_deref(), Some("pending"));
        assert!(session.origin_tx_hash.is_none());
        assert_eq!(shared.borrow().status_calls, 0);
    }

    #[test]
    fn upstream_status_errors_do_not_strand_executable_state() {
        let shared = Rc::new(RefCell::new(Shared {
            malformed_status: true,
            ..Shared::default()
        }));
        let mut host = MockHost(shared.clone());
        write_api_key(&mut host, JWT.as_bytes()).unwrap();
        let body=serde_json::to_vec(&serde_json::json!({"session_id":"status-error-session","swap_type":"EXACT_INPUT","origin_asset":"nep141:eth.omft.near","destination_asset":"dest","amount":"1000","recipient":WALLET,"deadline_seconds":900})).unwrap();
        let id = create_with_verifier(&mut host, "alice", &body, test_verify).unwrap();
        for _ in 0..3 {
            confirm_with_verifier(&mut host, "alice", &id, b"confirm", test_verify).unwrap();
        }
        assert!(refresh_with_verifier(&mut host, "alice", &id, b"refresh", test_verify).is_err());
        let session = load(&mut host, "alice", &id).unwrap();
        assert_eq!(session.state, "deposit_sent");
        assert!(session.last_error.is_some());
        assert_eq!(shared.borrow().status_calls, 1);
    }

    #[test]
    fn migrated_sent_session_does_not_reinspect_old_package_outbox() {
        let shared = Rc::new(RefCell::new(Shared::default()));
        let mut host = MockHost(shared.clone());
        write_api_key(&mut host, JWT.as_bytes()).unwrap();
        let body=serde_json::to_vec(&serde_json::json!({"session_id":"migrated-sent-session","swap_type":"EXACT_INPUT","origin_asset":"nep141:eth.omft.near","destination_asset":"dest","amount":"1000","recipient":WALLET,"deadline_seconds":900})).unwrap();
        let id = create_with_verifier(&mut host, "alice", &body, test_verify).unwrap();
        for _ in 0..3 {
            confirm_with_verifier(&mut host, "alice", &id, b"confirm", test_verify).unwrap();
        }
        let mut session = load(&mut host, "alice", &id).unwrap();
        session.origin_tx_hash = Some("0xabc".into());
        session.outbox_state = Some("success".into());
        session.state = "deposit_sent".into();
        save(&mut host, &session).unwrap();
        shared.borrow_mut().inspect_denied = true;

        refresh_with_verifier(&mut host, "alice", &id, b"refresh", test_verify).unwrap();
        assert_eq!(
            load(&mut host, "alice", &id).unwrap().state,
            "settled_success"
        );
        assert_eq!(shared.borrow().status_calls, 1);
    }
    fn bound_session(host: &mut MockHost) -> String {
        write_api_key(host, JWT.as_bytes()).unwrap();
        let request = serde_json::json!({"session_id":"bound-session","swap_type":"EXACT_INPUT","origin_asset":"nep141:eth.omft.near","destination_asset":"dest","amount":"1000","recipient":WALLET});
        create_with_verifier(
            host,
            "alice",
            &serde_json::to_vec(&request).unwrap(),
            test_verify,
        )
        .unwrap()
    }

    #[test]
    fn deadline_echo_compares_instants_not_text() {
        let mut host = MockHost(Rc::new(RefCell::new(Shared::default())));
        let id = bound_session(&mut host);
        let s = load(&mut host, "alice", &id).unwrap();
        let mut sent = s.quote.quote_request.clone();
        sent.deadline = iso_deadline(1_792_978_513_140, 900).unwrap();
        assert_eq!(sent.deadline, "2026-10-26T01:50:13.14Z");
        let mut got = s.quote.clone();
        got.quote_request.deadline = "2026-10-26T01:50:13.140Z".into();
        assert!(validate_echo(&sent, &got, &s.wallet_address, host.now_ms()).is_ok());
        got.quote_request.deadline = "2026-10-26T01:50:13.141Z".into();
        assert!(validate_echo(&sent, &got, &s.wallet_address, host.now_ms()).is_err());
        got.quote_request.deadline = "2026-10-26T01:50:13.140000001Z".into();
        assert!(validate_echo(&sent, &got, &s.wallet_address, host.now_ms()).is_err());
    }

    #[test]
    fn account_zero_address_change_rejects_prepare_stage_authorization_and_submission() {
        for transitions in 0..=3 {
            let shared = Rc::new(RefCell::new(Shared::default()));
            let mut host = MockHost(shared.clone());
            let id = bound_session(&mut host);
            for _ in 0..transitions {
                confirm_with_verifier(&mut host, "alice", &id, b"confirm", test_verify).unwrap();
            }
            let before = (shared.borrow().stage_calls, shared.borrow().confirm_calls);
            shared.borrow_mut().address_changed = true;
            assert!(
                confirm_with_verifier(&mut host, "alice", &id, b"confirm", test_verify)
                    .unwrap_err()
                    .contains("account")
            );
            assert!(
                refresh_with_verifier(&mut host, "alice", &id, b"refresh", test_verify)
                    .unwrap_err()
                    .contains("account")
            );
            assert_eq!(
                (shared.borrow().stage_calls, shared.borrow().confirm_calls),
                before
            );
            assert_eq!(shared.borrow().submit_calls, 0);
        }
    }

    #[test]
    fn ambiguous_confirmation_reconciles_without_another_broadcast_even_after_expiry() {
        let shared = Rc::new(RefCell::new(Shared::default()));
        let mut host = MockHost(shared.clone());
        let id = bound_session(&mut host);
        for _ in 0..2 {
            confirm_with_verifier(&mut host, "alice", &id, b"confirm", test_verify).unwrap();
        }
        shared.borrow_mut().confirm_fails = true;
        assert!(confirm_with_verifier(&mut host, "alice", &id, b"confirm", test_verify).is_err());
        assert_eq!(
            load(&mut host, "alice", &id).unwrap().state,
            "deposit_broadcast_pending"
        );
        // Inspection must not depend on a still-executable quote.
        let mut session = load(&mut host, "alice", &id).unwrap();
        session.quote.quote.deadline = Some("2000-01-01T00:00:00Z".into());
        save(&mut host, &session).unwrap();
        let mut restarted = MockHost(shared.clone());
        confirm_with_verifier(&mut restarted, "alice", &id, b"confirm", test_verify).unwrap();
        assert_eq!(shared.borrow().confirm_calls, 1);
        assert_eq!(
            load(&mut restarted, "alice", &id)
                .unwrap()
                .origin_tx_hash
                .as_deref(),
            Some("0xabc")
        );
    }

    #[test]
    fn outbox_refused_before_broadcast_fails_and_can_be_abandoned() {
        let shared = Rc::new(RefCell::new(Shared::default()));
        let mut host = MockHost(shared.clone());
        let id = bound_session(&mut host);
        for _ in 0..2 {
            confirm_with_verifier(&mut host, "alice", &id, b"confirm", test_verify).unwrap();
        }
        // Bloom policy refuses the confirmation: the entry moves to failed/
        // with no transaction hash, and the session keeps its marker.
        shared.borrow_mut().confirm_fails = true;
        assert!(confirm_with_verifier(&mut host, "alice", &id, b"confirm", test_verify).is_err());
        shared.borrow_mut().inspect_pending = true;
        assert!(
            abandon(&mut host, "alice", &id)
                .unwrap_err()
                .contains("cannot abandon")
        );
        shared.borrow_mut().outbox_location = Some("failed".into());
        shared.borrow_mut().failed_marker = Some("deny");
        confirm_with_verifier(&mut host, "alice", &id, b"confirm", test_verify).unwrap();
        let failed = load(&mut host, "alice", &id).unwrap();
        assert_eq!(failed.state, "deposit_failed");
        assert_eq!(failed.outbox_state.as_deref(), Some("failed"));
        abandon(&mut host, "alice", &id).unwrap();
        assert_eq!(load(&mut host, "alice", &id).unwrap().state, "abandoned");
        assert_eq!(shared.borrow().confirm_calls, 1);
    }

    /// Moves a confirmed session's entry to `failed/` without a hash, as a
    /// policy refusal, a local cancel or the expiry sweep would.
    fn session_with_failed_entry(
        marker: Option<&'static str>,
        broadcast_attempted: bool,
    ) -> (Rc<RefCell<Shared>>, MockHost, String) {
        let shared = Rc::new(RefCell::new(Shared::default()));
        let mut host = MockHost(shared.clone());
        let id = bound_session(&mut host);
        for _ in 0..2 {
            confirm_with_verifier(&mut host, "alice", &id, b"confirm", test_verify).unwrap();
        }
        shared.borrow_mut().confirm_fails = true;
        assert!(confirm_with_verifier(&mut host, "alice", &id, b"confirm", test_verify).is_err());
        let mut s = shared.borrow_mut();
        s.inspect_pending = true;
        s.outbox_location = Some("failed".into());
        s.failed_marker = marker;
        s.broadcast_attempted = broadcast_attempted;
        drop(s);
        (shared, host, id)
    }

    #[test]
    fn failed_entry_with_a_broadcast_attempt_cannot_be_abandoned() {
        // A lost broadcast reply leaves broadcast_attempted.json; the deposit
        // may land even though the entry later sits in failed/.
        let (_shared, mut host, id) = session_with_failed_entry(Some("deny"), true);
        refresh_with_verifier(&mut host, "alice", &id, b"refresh", test_verify).unwrap();
        assert_eq!(
            load(&mut host, "alice", &id).unwrap().state,
            "deposit_broadcast_pending"
        );
        assert!(
            abandon(&mut host, "alice", &id)
                .unwrap_err()
                .contains("cannot abandon")
        );
    }

    #[test]
    fn owner_declined_confirm_marks_deposit_failed_and_can_be_abandoned() {
        let shared = Rc::new(RefCell::new(Shared::default()));
        let mut host = MockHost(shared.clone());
        let id = bound_session(&mut host);
        for _ in 0..2 {
            confirm_with_verifier(&mut host, "alice", &id, b"confirm", test_verify).unwrap();
        }
        // Reproduce real Bloom on owner decline: petal::sdk::tx_confirm
        // collapses the error to "denied" and Bloom moves the entry to failed/
        // with no hash, no broadcast_attempted.json, and not signing_unknown.
        {
            let mut s = shared.borrow_mut();
            s.confirm_error = Some("denied".into());
            s.inspect_pending = true;
            s.outbox_location = Some("failed".into());
            s.failed_marker = Some("cancel");
        }
        assert!(confirm_with_verifier(&mut host, "alice", &id, b"confirm", test_verify).is_err());
        let failed = load(&mut host, "alice", &id).unwrap();
        assert_eq!(failed.state, "deposit_failed");
        assert_eq!(failed.outbox_state.as_deref(), Some("failed"));
        abandon(&mut host, "alice", &id).unwrap();
        assert_eq!(load(&mut host, "alice", &id).unwrap().state, "abandoned");
    }

    #[test]
    fn pending_confirm_error_stays_deposit_broadcast_pending_and_reconfirms_in_place() {
        let shared = Rc::new(RefCell::new(Shared::default()));
        let mut host = MockHost(shared.clone());
        let id = bound_session(&mut host);
        for _ in 0..2 {
            confirm_with_verifier(&mut host, "alice", &id, b"confirm", test_verify).unwrap();
        }
        {
            let mut s = shared.borrow_mut();
            s.confirm_error = Some("transient confirm error while entry remains pending".into());
            s.inspect_pending = true;
            s.outbox_location = Some("pending".into());
        }
        assert!(confirm_with_verifier(&mut host, "alice", &id, b"confirm", test_verify).is_err());
        let after_err = load(&mut host, "alice", &id).unwrap();
        assert_eq!(after_err.state, "deposit_broadcast_pending");
        assert!(after_err.last_error.is_some());
        let calls_after_error = shared.borrow().confirm_calls;
        // Next confirm while entry is still in pending/ re-calls tx_confirm
        // for the same outbox id so Bloom can resume or reconcile, and clears
        // last_error on success.
        {
            let mut s = shared.borrow_mut();
            s.confirm_error = None;
            s.approval_required = true;
        }
        confirm_with_verifier(&mut host, "alice", &id, b"confirm", test_verify).unwrap();
        assert_eq!(shared.borrow().confirm_calls, calls_after_error + 1);
        let retried = load(&mut host, "alice", &id).unwrap();
        assert_eq!(retried.state, "approval_required");
        assert_eq!(retried.last_error, None);
    }

    #[test]
    fn pending_entry_with_attempt_hash_reconfirms_while_quote_is_valid() {
        let shared = Rc::new(RefCell::new(Shared::default()));
        let mut host = MockHost(shared.clone());
        let id = bound_session(&mut host);
        for _ in 0..2 {
            confirm_with_verifier(&mut host, "alice", &id, b"confirm", test_verify).unwrap();
        }
        // Failed broadcast: Bloom keeps the entry in pending/ and returns the
        // hash from its broadcast_attempted marker.
        {
            let mut s = shared.borrow_mut();
            s.confirm_error = Some("rpc node rejected broadcast".into());
            s.inspect_pending = true;
            s.inspect_tx_hash = Some("0xattempt".into());
            s.outbox_location = Some("pending".into());
        }
        assert!(confirm_with_verifier(&mut host, "alice", &id, b"confirm", test_verify).is_err());
        assert!(load(&mut host, "alice", &id).unwrap().last_error.is_some());
        let calls_after_error = shared.borrow().confirm_calls;
        // While the entry is in pending/ and the quote is valid, confirm must
        // re-call tx_confirm (so Bloom resends the same bytes) instead of
        // treating the attempt-marker hash as deposit_sent.
        shared.borrow_mut().confirm_error = None;
        confirm_with_verifier(&mut host, "alice", &id, b"confirm", test_verify).unwrap();
        assert_eq!(shared.borrow().confirm_calls, calls_after_error + 1);
        let session = load(&mut host, "alice", &id).unwrap();
        assert_eq!(session.state, "deposit_broadcast_pending");
        assert_eq!(session.last_error, None);
    }

    #[test]
    fn reconfirm_from_deposit_sent_or_pending_deposit_preserves_state() {
        for initial in ["deposit_sent", "pending_deposit"] {
            let shared = Rc::new(RefCell::new(Shared::default()));
            let mut host = MockHost(shared.clone());
            let id = bound_session(&mut host);
            for _ in 0..2 {
                confirm_with_verifier(&mut host, "alice", &id, b"confirm", test_verify).unwrap();
            }
            let mut session = load(&mut host, "alice", &id).unwrap();
            session.state = initial.into();
            save(&mut host, &session).unwrap();
            {
                let mut s = shared.borrow_mut();
                s.inspect_pending = true;
                s.outbox_location = Some("pending".into());
            }
            confirm_with_verifier(&mut host, "alice", &id, b"confirm", test_verify).unwrap();
            let after = load(&mut host, "alice", &id).unwrap();
            assert_eq!(after.state, initial);
        }
    }

    #[test]
    fn signing_unknown_state_blocks_deposit_failed_and_abandon() {
        let shared = Rc::new(RefCell::new(Shared::default()));
        let mut host = MockHost(shared.clone());
        let id = bound_session(&mut host);
        for _ in 0..2 {
            confirm_with_verifier(&mut host, "alice", &id, b"confirm", test_verify).unwrap();
        }
        {
            let mut s = shared.borrow_mut();
            s.confirm_error = Some("denied".into());
            s.inspect_pending = true;
            s.outbox_location = Some("failed".into());
            s.failed_marker = Some("cancel");
            s.signing_unknown = true;
        }
        assert!(confirm_with_verifier(&mut host, "alice", &id, b"confirm", test_verify).is_err());
        assert_eq!(
            load(&mut host, "alice", &id).unwrap().state,
            "deposit_broadcast_pending"
        );
        assert!(abandon(&mut host, "alice", &id).is_err());
    }

    #[test]
    fn declined_swap_recovers_after_failed_inspection_and_quote_expiry() {
        let shared = Rc::new(RefCell::new(Shared::default()));
        let mut host = MockHost(shared.clone());
        let id = bound_session(&mut host);
        for _ in 0..2 {
            confirm_with_verifier(&mut host, "alice", &id, b"confirm", test_verify).unwrap();
        }
        // Owner declines and the immediate post-error inspection fails.
        {
            let mut s = shared.borrow_mut();
            s.confirm_error = Some("denied".into());
            s.inspect_denied = true;
            s.inspect_pending = true;
            s.outbox_location = Some("failed".into());
            s.failed_marker = Some("cancel");
        }
        assert!(confirm_with_verifier(&mut host, "alice", &id, b"confirm", test_verify).is_err());
        assert_eq!(
            load(&mut host, "alice", &id).unwrap().state,
            "deposit_broadcast_pending"
        );
        // Quote expires before the next confirm, and inspection works again.
        let mut session = load(&mut host, "alice", &id).unwrap();
        session.quote.quote.deadline = Some("2000-01-01T00:00:00Z".into());
        save(&mut host, &session).unwrap();
        shared.borrow_mut().inspect_denied = false;
        confirm_with_verifier(&mut host, "alice", &id, b"confirm", test_verify).unwrap();
        assert_eq!(
            load(&mut host, "alice", &id).unwrap().state,
            "deposit_failed"
        );
        abandon(&mut host, "alice", &id).unwrap();
        assert_eq!(load(&mut host, "alice", &id).unwrap().state, "abandoned");
    }

    #[test]
    fn failed_entry_without_broadcast_or_signing_unknown_can_be_abandoned() {
        let (_shared, mut host, id) = session_with_failed_entry(Some("cancel"), false);
        refresh_with_verifier(&mut host, "alice", &id, b"refresh", test_verify).unwrap();
        assert_eq!(
            load(&mut host, "alice", &id).unwrap().state,
            "deposit_failed"
        );
        abandon(&mut host, "alice", &id).unwrap();
        assert_eq!(load(&mut host, "alice", &id).unwrap().state, "abandoned");
    }

    #[test]
    fn unreadable_broadcast_marker_is_not_treated_as_absent() {
        let (shared, mut host, id) = session_with_failed_entry(Some("deny"), false);
        shared.borrow_mut().marker_unreadable = true;
        assert!(refresh_with_verifier(&mut host, "alice", &id, b"refresh", test_verify).is_err());
        assert!(abandon(&mut host, "alice", &id).is_err());
        assert_ne!(load(&mut host, "alice", &id).unwrap().state, "abandoned");
    }

    #[test]
    fn refresh_fails_a_policy_denied_entry_and_allows_abandon() {
        let (_shared, mut host, id) = session_with_failed_entry(Some("deny"), false);
        refresh_with_verifier(&mut host, "alice", &id, b"refresh", test_verify).unwrap();
        assert_eq!(
            load(&mut host, "alice", &id).unwrap().state,
            "deposit_failed"
        );
        abandon(&mut host, "alice", &id).unwrap();
        assert_eq!(load(&mut host, "alice", &id).unwrap().state, "abandoned");
    }

    #[test]
    fn direct_abandon_records_the_refusal_before_abandoning() {
        let (_shared, mut host, id) = session_with_failed_entry(Some("deny"), false);
        abandon(&mut host, "alice", &id).unwrap();
        let s = load(&mut host, "alice", &id).unwrap();
        assert_eq!(s.state, "abandoned");
        assert_eq!(s.outbox_state.as_deref(), Some("failed"));
        let steps: Vec<_> = s.history.iter().map(|h| h.to.as_str()).collect();
        assert_eq!(steps[steps.len() - 2..], ["deposit_failed", "abandoned"]);
    }

    #[test]
    fn broadcast_outbox_entry_cannot_be_abandoned_even_after_failure() {
        let shared = Rc::new(RefCell::new(Shared::default()));
        let mut host = MockHost(shared.clone());
        let id = bound_session(&mut host);
        for _ in 0..3 {
            confirm_with_verifier(&mut host, "alice", &id, b"confirm", test_verify).unwrap();
        }
        shared.borrow_mut().outbox_location = Some("failed".into());
        assert!(abandon(&mut host, "alice", &id).is_err());
        assert_eq!(
            load(&mut host, "alice", &id).unwrap().state,
            "deposit_broadcast_pending"
        );
    }

    #[test]
    fn broker_approval_retries_the_same_outbox_without_restaging() {
        let shared = Rc::new(RefCell::new(Shared::default()));
        let mut host = MockHost(shared.clone());
        let id = bound_session(&mut host);
        for _ in 0..2 {
            confirm_with_verifier(&mut host, "alice", &id, b"confirm", test_verify).unwrap();
        }
        shared.borrow_mut().approval_required = true;
        confirm_with_verifier(&mut host, "alice", &id, b"confirm", test_verify).unwrap();
        let pending = load(&mut host, "alice", &id).unwrap();
        assert_eq!(pending.state, "approval_required");
        assert_eq!(pending.approval.unwrap()["action_id"], "broker-approval");
        shared.borrow_mut().approval_required = false;
        confirm_with_verifier(&mut host, "alice", &id, b"confirm", test_verify).unwrap();
        assert_eq!(
            load(&mut host, "alice", &id).unwrap().outbox_id,
            pending.outbox_id
        );
        assert_eq!(shared.borrow().stage_calls, 1);
        assert_eq!(shared.borrow().confirm_calls, 2);
    }

    #[test]
    fn legacy_unbound_session_remains_readable_but_cannot_execute() {
        let shared = Rc::new(RefCell::new(Shared::default()));
        let mut host = MockHost(shared.clone());
        let id = bound_session(&mut host);
        let session = load(&mut host, "alice", &id).unwrap();
        let mut raw = serde_json::to_value(&session).unwrap();
        raw.as_object_mut().unwrap().remove("account");
        host.put(&session.key(), &serde_json::to_vec(&raw).unwrap(), false)
            .unwrap();
        assert!(load(&mut host, "alice", &id).unwrap().account.is_none());
        assert!(
            confirm_with_verifier(&mut host, "alice", &id, b"confirm", test_verify)
                .unwrap_err()
                .contains("legacy session")
        );
        assert_eq!(shared.borrow().stage_calls, 0);
    }
    #[test]
    fn outbox_sender_mismatch_cannot_be_confirmed_or_submitted() {
        let shared = Rc::new(RefCell::new(Shared::default()));
        let mut host = MockHost(shared.clone());
        let id = bound_session(&mut host);
        for _ in 0..2 {
            confirm_with_verifier(&mut host, "alice", &id, b"confirm", test_verify).unwrap();
        }
        shared.borrow_mut().wrong_outbox_sender = true;
        assert!(confirm_with_verifier(&mut host, "alice", &id, b"confirm", test_verify).is_err());
        assert!(refresh_with_verifier(&mut host, "alice", &id, b"refresh", test_verify).is_err());
        assert_eq!(shared.borrow().confirm_calls, 0);
        assert_eq!(shared.borrow().submit_calls, 0);
    }
    #[test]
    fn reconciliation_finds_outbox_after_moving_out_of_pending() {
        for location in ["sent", "failed"] {
            let shared = Rc::new(RefCell::new(Shared::default()));
            let mut host = MockHost(shared.clone());
            let id = bound_session(&mut host);
            for _ in 0..2 {
                confirm_with_verifier(&mut host, "alice", &id, b"confirm", test_verify).unwrap();
            }
            shared.borrow_mut().outbox_location = Some(location.into());
            crate::outbox::verify_owned(
                &mut host,
                &load(&mut MockHost(shared.clone()), "alice", &id).unwrap(),
            )
            .unwrap();
            assert_eq!(shared.borrow().confirm_calls, 0);
        }
    }
    #[test]
    fn account_zero_is_scoped_to_the_selected_wallet() {
        let shared = Rc::new(RefCell::new(Shared::default()));
        shared.borrow_mut().selected_wallet = Some("bob".into());
        let mut host = MockHost(shared.clone());
        write_api_key(&mut host, JWT.as_bytes()).unwrap();
        let request = serde_json::json!({"session_id":"bob-session","swap_type":"EXACT_INPUT","origin_asset":"nep141:eth.omft.near","destination_asset":"dest","amount":"1000","recipient":WALLET});
        let id = create_with_verifier(
            &mut host,
            "bob",
            &serde_json::to_vec(&request).unwrap(),
            test_verify,
        )
        .unwrap();
        for _ in 0..3 {
            confirm_with_verifier(&mut host, "bob", &id, b"confirm", test_verify).unwrap();
        }
        assert_eq!(shared.borrow().staged_tx.as_ref().unwrap().wallet, "bob");
        assert_eq!(
            load(&mut host, "bob", &id).unwrap().account.unwrap().number,
            0
        );
    }

    #[test]
    fn active_account_projection_allows_quote_and_normal_staging() {
        let shared = Rc::new(RefCell::new(Shared::default()));
        let mut host = MockHost(shared.clone());
        let id = bound_session(&mut host);
        assert_eq!(shared.borrow().quote_calls, 1);
        for _ in 0..2 {
            confirm_with_verifier(&mut host, "alice", &id, b"confirm", test_verify).unwrap();
        }
        assert_eq!(shared.borrow().stage_calls, 1);
        assert_eq!(shared.borrow().confirm_calls, 0);
    }

    #[test]
    fn non_active_or_address_only_account_is_refused_before_upstream_work() {
        for rejected in ["retired", "address_only", "missing_projection"] {
            let shared = Rc::new(RefCell::new(Shared::default()));
            {
                let mut state = shared.borrow_mut();
                state.retired_account = rejected == "retired";
                state.address_only_account = rejected == "address_only";
                state.missing_account_projection = rejected == "missing_projection";
            }
            let mut host = MockHost(shared.clone());
            // An address exists in every case: address syntax alone must not
            // allow a new executable quote or create a session reservation.
            assert_eq!(
                crate::accounts::address_for_account(&mut host, "alice", 0).unwrap(),
                WALLET
            );
            write_api_key(&mut host, JWT.as_bytes()).unwrap();
            let request = serde_json::json!({"session_id":"rejected-account", "swap_type":"EXACT_INPUT", "origin_asset":"nep141:eth.omft.near", "destination_asset":"dest", "amount":"1000", "recipient":"recipient"});
            assert!(
                create_with_verifier(
                    &mut host,
                    "alice",
                    &serde_json::to_vec(&request).unwrap(),
                    test_verify
                )
                .is_err(),
                "{rejected}"
            );
            let state = shared.borrow();
            assert_eq!(state.http_calls, 0, "{rejected}");
            assert_eq!(state.quote_calls, 0, "{rejected}");
            assert_eq!(state.stage_calls, 0, "{rejected}");
            assert_eq!(state.confirm_calls, 0, "{rejected}");
            assert!(
                !state.store.keys().any(|key| key.starts_with("swaps/")),
                "{rejected}"
            );
        }
    }

    #[test]
    fn missing_account_zero_address_never_falls_back_to_wallet_root() {
        let shared = Rc::new(RefCell::new(Shared::default()));
        shared.borrow_mut().missing_zero_address = true;
        let mut host = MockHost(shared.clone());
        assert!(
            crate::accounts::address(&mut host, "alice")
                .unwrap_err()
                .contains("zero address missing")
        );
    }

    #[test]
    fn missing_account_identity_blocks_preparation_and_staging() {
        for prepare_first in [false, true] {
            let shared = Rc::new(RefCell::new(Shared::default()));
            let mut host = MockHost(shared.clone());
            let id = bound_session(&mut host);
            if prepare_first {
                confirm_with_verifier(&mut host, "alice", &id, b"confirm", test_verify).unwrap();
            }
            shared.borrow_mut().missing_zero_address = true;
            assert!(
                confirm_with_verifier(&mut host, "alice", &id, b"confirm", test_verify)
                    .unwrap_err()
                    .contains("zero address missing")
            );
            assert_eq!(shared.borrow().stage_calls, 0);
            assert_eq!(shared.borrow().confirm_calls, 0);
            assert_eq!(shared.borrow().submit_calls, 0);
        }
    }

    #[test]
    fn a_session_rebound_to_another_account_is_rejected_before_outbox() {
        let shared = Rc::new(RefCell::new(Shared::default()));
        let mut host = MockHost(shared.clone());
        let id = bound_session(&mut host);
        let mut session = load(&mut host, "alice", &id).unwrap();
        session.account.as_mut().unwrap().number = 7;
        save(&mut host, &session).unwrap();
        assert!(
            confirm_with_verifier(&mut host, "alice", &id, b"confirm", test_verify)
                .unwrap_err()
                .contains("not found")
        );
        assert!(
            refresh_with_verifier(&mut host, "alice", &id, b"refresh", test_verify)
                .unwrap_err()
                .contains("not found")
        );
        assert_eq!(shared.borrow().stage_calls, 0);
        assert_eq!(shared.borrow().confirm_calls, 0);
        assert_eq!(shared.borrow().submit_calls, 0);
    }

    #[test]
    fn emitted_swap_path_includes_wallet_and_numbered_account() {
        assert_eq!(swap_link("alice", 0, "x"), "swaps/alice/0/x");
        assert_eq!(swap_link("alice", 1, "x"), "swaps/alice/1/x");
    }

    #[test]
    fn latest_record_projects_to_selected_account_route() {
        let raw = br#"{"id":"account-zero","path":"obsolete"}"#;
        for account in [0, 1] {
            let projected = project_latest("alice", account, raw).unwrap();
            let doc: serde_json::Value = serde_json::from_slice(&projected).unwrap();
            assert_eq!(doc["id"], "account-zero");
            assert_eq!(doc["path"], format!("swaps/alice/{account}/account-zero"));
        }
    }

    #[test]
    fn latest_record_with_maximum_route_segments_fits_the_read_limit() {
        let wallet = "w".repeat(64);
        let id = "i".repeat(64);
        let raw = serde_json::to_vec(&serde_json::json!({"id": id})).unwrap();
        let projected = project_latest(&wallet, u32::MAX, &raw).unwrap();
        assert!(projected.len() > 128);
        assert!(projected.len() <= 512);
    }

    #[test]
    fn account_one_uses_numbered_address_balance_and_outbox() {
        let shared = Rc::new(RefCell::new(Shared::default()));
        shared.borrow_mut().selected_account = 1;
        let mut host = MockHost(shared.clone());
        write_api_key(&mut host, JWT.as_bytes()).unwrap();
        let request = serde_json::json!({"session_id":"account-one", "swap_type":"EXACT_INPUT", "origin_asset":"nep141:eth.omft.near", "destination_asset":"dest", "amount":"1000", "recipient":WALLET});
        let id = create_with_verifier_for_account(
            &mut host,
            "alice",
            1,
            &serde_json::to_vec(&request).unwrap(),
            test_verify,
        )
        .unwrap();
        assert_eq!(
            load(&mut host, "alice", &id)
                .unwrap()
                .account
                .unwrap()
                .number,
            1
        );
        for _ in 0..3 {
            confirm_with_verifier(&mut host, "alice", &id, b"confirm", test_verify).unwrap();
        }
        assert_eq!(shared.borrow().stage_calls, 1);
    }

    #[test]
    fn request_cannot_select_another_account() {
        let request = serde_json::json!({"session_id":"bound-session","swap_type":"EXACT_INPUT","origin_asset":"nep141:eth.omft.near","destination_asset":"dest","amount":"1000","recipient":WALLET});
        for (key, value) in [
            ("account", serde_json::json!(7)),
            ("account_fingerprint", serde_json::json!("aa".repeat(32))),
            ("derivation_path", serde_json::json!("m/44'/60'/0'/0/7")),
        ] {
            let mut input = request.clone();
            input[key] = value;
            assert!(serde_json::from_value::<NewSwapRequest>(input).is_err());
        }
    }

    #[test]
    fn a_lock_left_unreadable_by_a_crashed_write_is_reclaimed_rather_than_wedging_the_session() {
        // `put-new` creates the key before it flushes the body, so a write that
        // dies in between leaves a lock that exists but cannot be parsed. Every
        // session operation takes this lock first, so refusing to reclaim it
        // would make the session permanently unusable.
        for debris in [Vec::new(), b"{".to_vec(), b"null".to_vec()] {
            let shared = Rc::new(RefCell::new(Shared::default()));
            let mut host = MockHost(shared.clone());
            let id = bound_session(&mut host);
            shared
                .borrow_mut()
                .store
                .insert(format!("locks/swaps/alice/{id}"), debris);
            confirm_with_verifier(&mut host, "alice", &id, b"confirm", test_verify).unwrap();
            assert_eq!(load(&mut host, "alice", &id).unwrap().state, "prepared");
        }
    }

    #[test]
    fn a_live_lock_is_still_refused_while_it_holds() {
        let shared = Rc::new(RefCell::new(Shared::default()));
        let mut host = MockHost(shared.clone());
        let id = bound_session(&mut host);
        let held = serde_json::json!({"owner":"someone-else","expires_ms":u64::MAX}).to_string();
        shared
            .borrow_mut()
            .store
            .insert(format!("locks/swaps/alice/{id}"), held.into_bytes());
        assert!(confirm_with_verifier(&mut host, "alice", &id, b"confirm", test_verify).is_err());
        assert_eq!(shared.borrow().stage_calls, 0);
    }

    #[test]
    fn abandoning_is_refused_while_a_staged_outbox_entry_may_exist() {
        let shared = Rc::new(RefCell::new(Shared {
            stage_fails: true,
            ..Shared::default()
        }));
        let mut host = MockHost(shared.clone());
        let id = bound_session(&mut host);
        confirm_with_verifier(&mut host, "alice", &id, b"confirm", test_verify).unwrap();
        assert!(confirm_with_verifier(&mut host, "alice", &id, b"confirm", test_verify).is_err());
        assert_eq!(
            load(&mut host, "alice", &id).unwrap().state,
            "staging_ambiguous"
        );
        assert!(
            abandon(&mut host, "alice", &id)
                .unwrap_err()
                .contains("reconcile the outbox first")
        );
        assert_eq!(
            load(&mut host, "alice", &id).unwrap().state,
            "staging_ambiguous"
        );
    }

    #[test]
    fn a_quoted_swap_can_still_be_abandoned() {
        let shared = Rc::new(RefCell::new(Shared::default()));
        let mut host = MockHost(shared);
        let id = bound_session(&mut host);
        abandon(&mut host, "alice", &id).unwrap();
        assert_eq!(load(&mut host, "alice", &id).unwrap().state, "abandoned");
    }

    #[test]
    fn refresh_does_not_poll_upstream_before_the_deposit_has_an_origin_transaction() {
        // Upstream answers about the deposit address, not about this session,
        // so a swap the owner has only quoted or prepared must not be moved to
        // a settled state by it and left unconfirmable. Once an outbox entry
        // exists the hash comes from that entry first, which
        // `refresh_does_not_poll_upstream_before_outbox_has_a_hash` covers.
        for transitions in 0..=1 {
            let shared = Rc::new(RefCell::new(Shared::default()));
            let mut host = MockHost(shared.clone());
            let id = bound_session(&mut host);
            for _ in 0..transitions {
                confirm_with_verifier(&mut host, "alice", &id, b"confirm", test_verify).unwrap();
            }
            let before = load(&mut host, "alice", &id).unwrap().state;
            refresh_with_verifier(&mut host, "alice", &id, b"refresh", test_verify).unwrap();
            assert_eq!(shared.borrow().status_calls, 0, "{before}");
            let session = load(&mut host, "alice", &id).unwrap();
            assert!(!session.terminal(), "{before} became {}", session.state);
            confirm_with_verifier(&mut host, "alice", &id, b"confirm", test_verify).unwrap();
        }
    }
}
