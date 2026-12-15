//! Network-gated checks against Stellar testnet.
//!
//! These are `#[ignore]`d: they need the internet, and the fixed-ledger one
//! depends on events RPC only retains for about a week. Run them deliberately:
//!
//! ```text
//! cargo test -p root-ingest --test live_testnet -- --ignored --nocapture
//! ```

use root_ingest::{Poller, Progress, SorobanRpc, VaultAddress, VaultScanner};

const RPC: &str = "https://soroban-testnet.stellar.org";
const NATIVE_SAC: &str = "CDLZFC3SYJYDZT7K67VZ75HPJVIEUVNIXF47ZG2FB2RMQQVU2HHGCYSC";

/// The vault paid during the feasibility spike, ledgers 6269343–6269350.
const SPIKE_VAULT: &str = "CA6EUBUDBJHXTMTJCPE7GDXBOAJTPRENYCMRR4KI5IUNLH2Z3VGLMYZZ";
const SPIKE_START_LEDGER: u32 = 6_269_343;

#[tokio::test]
#[ignore = "needs network; events age out of RPC retention after ~1 week"]
async fn drains_a_busy_range_without_truncating() {
    let rpc = SorobanRpc::new(RPC);
    let scanner = VaultScanner::new(VaultAddress::parse(SPIKE_VAULT).unwrap())
        .accepting([NATIVE_SAC.to_owned()]);

    // 200 is the page size that silently truncated during the spike: the
    // range is busy enough that the deposits sit behind a full page.
    let mut poller = Poller::from_ledger(vec![NATIVE_SAC.to_owned()], SPIKE_START_LEDGER)
        .with_limit(200);

    let outcome = rpc.drain(&mut poller, &scanner, 50).await.expect("drain");

    println!(
        "drained {} pages, caught up to {:?}, {} credits",
        outcome.pages,
        outcome.caught_up_to,
        outcome.credits.len()
    );
    for c in &outcome.credits {
        println!("  ledger {} customer {:?} amount {}", c.ledger, c.customer_id, c.amount);
    }

    assert!(outcome.pages > 1, "range should span multiple pages at limit 200");

    let total: i128 = outcome.credits.iter().map(|c| c.amount).sum();
    let ids: Vec<_> = outcome.credits.iter().map(|c| c.customer_id).collect();

    assert_eq!(ids, vec![Some(1001), Some(1002), Some(7777)]);
    assert_eq!(total, 45_000_000, "must match the on-chain balance");
}

#[tokio::test]
#[ignore = "needs network"]
async fn poller_terminates_and_advances_its_cursor() {
    let rpc = SorobanRpc::new(RPC);

    // Start near the tip so this stays cheap and never ages out. RPC rejects
    // a startLedger outside the retention window, so ask rather than guess.
    let latest = rpc.latest_ledger().await.expect("latest ledger");

    let scanner = VaultScanner::new(VaultAddress::parse(SPIKE_VAULT).unwrap());
    let mut poller =
        Poller::from_ledger(vec![NATIVE_SAC.to_owned()], latest.saturating_sub(5)).with_limit(200);

    let first = rpc.fetch_page(&poller).await.expect("page");
    let before = poller.cursor().map(str::to_owned);
    let progress = poller.advance(&first).expect("advance");
    let after = poller.cursor().map(str::to_owned);

    assert!(after.is_some(), "cursor must be set after a page");
    assert_ne!(before, after, "cursor must advance");

    // Whatever the first page said, a bounded drain must terminate.
    let outcome = rpc.drain(&mut poller, &scanner, 50).await.expect("drain");
    println!("progress={progress:?} pages={} caught_up={:?}", outcome.pages, outcome.caught_up_to);

    if let Progress::CaughtUp { latest_ledger } = progress {
        assert!(latest_ledger >= latest.saturating_sub(5));
    }
}
