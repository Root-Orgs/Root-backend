//! Parser tests against events captured verbatim from Stellar testnet.
//!
//! `fixtures/transfer_events.json` is a real Soroban RPC `getEvents` slice
//! from ledgers 6269343–6269350: three deposits to our vault's muxed customer
//! addresses, plus three unrelated transfers that happened to share those
//! ledgers. Nothing here is hand-written, so the fixtures cannot drift away
//! from what the network actually emits.

use root_ingest::{Credit, Movement, TransferEvent, VaultAddress, VaultScanner};
use serde_json::Value;

/// The vault these fixtures were paid into.
const VAULT: &str = "CA6EUBUDBJHXTMTJCPE7GDXBOAJTPRENYCMRR4KI5IUNLH2Z3VGLMYZZ";
/// Native XLM SAC on testnet.
const NATIVE_SAC: &str = "CDLZFC3SYJYDZT7K67VZ75HPJVIEUVNIXF47ZG2FB2RMQQVU2HHGCYSC";

fn fixtures() -> Vec<Value> {
    serde_json::from_str(include_str!("fixtures/transfer_events.json")).expect("valid fixtures")
}

fn parsed() -> Vec<TransferEvent> {
    TransferEvent::parse_batch(&fixtures()).expect("every fixture parses")
}

fn scanner() -> VaultScanner {
    VaultScanner::new(VaultAddress::parse(VAULT).unwrap())
}

#[test]
fn parses_every_real_event_without_error() {
    // Includes both data shapes. If either regresses, this fails loudly
    // rather than silently dropping money.
    assert_eq!(parsed().len(), 6);
}

#[test]
fn both_data_shapes_survive_the_same_batch() {
    let events = parsed();
    let muxed = events.iter().filter(|e| e.to_muxed_id.is_some()).count();
    let bare = events.iter().filter(|e| e.to_muxed_id.is_none()).count();

    assert_eq!(muxed, 3, "map-shaped events with to_muxed_id");
    assert_eq!(bare, 3, "bare i128 events with no attribution");
}

#[test]
fn attributes_the_three_deposits_to_the_right_customers() {
    let credits = scanner().scan(parsed().iter());

    let got: Vec<_> = credits
        .iter()
        .map(|c| (c.customer_id, c.amount))
        .collect();

    assert_eq!(
        got,
        vec![
            (Some(1001), 25_000_000),
            (Some(1002), 13_000_000),
            (Some(7777), 7_000_000),
        ]
    );
}

#[test]
fn credited_total_matches_the_on_chain_balance() {
    // The contract reported exactly this after the three deposits.
    let total: i128 = scanner().scan(parsed().iter()).iter().map(|c| c.amount).sum();
    assert_eq!(total, 45_000_000);
}

#[test]
fn ignores_transfers_to_other_addresses() {
    // Three of the six fixtures are strangers' payments in the same ledgers.
    let credits = scanner().scan(parsed().iter());
    assert_eq!(credits.len(), 3);
    assert!(credits.iter().all(|c| c.customer_id.is_some()));
}

#[test]
fn carries_provenance_for_every_credit() {
    for c in scanner().scan(parsed().iter()) {
        assert!(!c.tx_hash.is_empty());
        assert!(!c.cursor.is_empty());
        assert!(c.ledger >= 6_269_343);
        assert_eq!(c.asset, "native");
        assert!(c.closed_at.starts_with("2026-12-15"));
    }
}

#[test]
fn cursors_are_unique_and_ordered() {
    let credits = scanner().scan(parsed().iter());
    let cursors: Vec<_> = credits.iter().map(|c| c.cursor.clone()).collect();

    let mut sorted = cursors.clone();
    sorted.sort();
    sorted.dedup();

    assert_eq!(sorted.len(), cursors.len(), "cursors must be unique");
    assert_eq!(sorted, cursors, "cursors must already be ascending");
}

#[test]
fn token_allowlist_rejects_unknown_assets() {
    let events = parsed();

    let permissive = scanner();
    assert_eq!(permissive.scan(events.iter()).len(), 3);

    let strict = scanner().accepting([NATIVE_SAC.to_owned()]);
    assert_eq!(strict.scan(events.iter()).len(), 3);

    // A worthless token minted by an attacker and paid into a customer's
    // deposit address must not produce a credit.
    let locked_down = scanner().accepting(["CSOMEOTHERTOKEN".to_owned()]);
    assert!(locked_down.scan(events.iter()).is_empty());
}

#[test]
fn a_vaults_own_withdrawal_is_recorded_as_a_debit() {
    // The worker sees withdrawals in the same stream. Classifying them as
    // outgoing is what lets Root's ledger follow the chain down as well as
    // up; discarding them leaves the balance permanently overstated.
    let mut event = parsed().into_iter().find(|e| e.to_muxed_id.is_some()).unwrap();
    event.from = VAULT.to_owned();
    event.to = "GDOEJM2XBNEHHT4MYKTVNUVWXMS2NFBSPB2AVIE5LOF4CHNLG2WGOUNG".to_owned();

    match scanner().classify(&event) {
        Some(Movement::Out(debit)) => {
            assert_eq!(debit.amount, 25_000_000);
            assert_eq!(debit.to, "GDOEJM2XBNEHHT4MYKTVNUVWXMS2NFBSPB2AVIE5LOF4CHNLG2WGOUNG");
        }
        other => panic!("expected an outgoing movement, got {other:?}"),
    }
}

#[test]
fn incoming_transfers_still_classify_as_credits() {
    let events = parsed();
    let movements = scanner().scan_movements(events.iter());

    assert_eq!(movements.len(), 3);
    assert!(movements.iter().all(|m| matches!(m, Movement::In(_))));
}

#[test]
fn a_vaults_own_withdrawal_is_never_credited_back() {
    // Rewrite a real deposit so it originates from the vault itself, which is
    // what an outgoing withdrawal looks like in the same event stream.
    let mut event = parsed().into_iter().find(|e| e.to_muxed_id.is_some()).unwrap();
    event.from = VAULT.to_owned();

    assert_eq!(scanner().credit(&event), None);
}

#[test]
fn non_positive_amounts_are_refused() {
    let mut event = parsed().into_iter().find(|e| e.to_muxed_id.is_some()).unwrap();

    for bad in [0, -1, i128::MIN] {
        event.amount = bad;
        assert_eq!(scanner().credit(&event), None, "amount {bad}");
    }
}

#[test]
fn a_direct_payment_to_the_vault_is_kept_but_uncredited() {
    // Must be recorded (it is real money) without being attributed to a
    // customer — the case that silently vanishes in a naive parser.
    let mut event = parsed().into_iter().find(|e| e.to_muxed_id.is_some()).unwrap();
    event.to_muxed_id = None;

    let credit = scanner().credit(&event).expect("still a credit");
    assert_eq!(credit.customer_id, None);
    assert_eq!(credit.amount, 25_000_000);
}

#[test]
fn customer_zero_is_distinct_from_no_customer() {
    let mut event = parsed().into_iter().find(|e| e.to_muxed_id.is_some()).unwrap();

    event.to_muxed_id = Some(0);
    let as_customer: Option<Credit> = scanner().credit(&event);
    assert_eq!(as_customer.unwrap().customer_id, Some(0));

    event.to_muxed_id = None;
    assert_eq!(scanner().credit(&event).unwrap().customer_id, None);
}

#[test]
fn another_vaults_deposits_are_not_ours() {
    let other = VaultScanner::new(
        VaultAddress::parse("CBJCYSFNWHN5M47FJIRADKPJQHWC3473SKPAUIWH76C3RJKRALKX55AF").unwrap(),
    );
    assert!(other.scan(parsed().iter()).is_empty());
}
