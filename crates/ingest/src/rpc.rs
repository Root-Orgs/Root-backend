//! Paging through Soroban RPC `getEvents` without losing deposits.
//!
//! Two ways this goes wrong quietly, both of which cost real money:
//!
//! 1. **Truncation.** `getEvents` caps each response. A busy ledger range
//!    returns a full page and *no indication* that more remain — during the
//!    spike for this project, a 60-ledger query came back with 200 events,
//!    none of them ours, and no error. Treating a full page as the end of the
//!    range drops every deposit behind it. The rule here: a page that comes
//!    back full is never "done", it is always "ask again".
//!
//! 2. **Retention.** RPC keeps roughly a week of events. A worker that was
//!    down longer than that resumes from a cursor the server no longer has,
//!    and the ledgers in between are simply gone. That must be a loud error
//!    reconciled against the chain, not a silent restart from `latestLedger`.
//!
//! The state machine below is pure so both rules can be tested without a
//! network; [`SorobanRpc`] is the thin IO wrapper that drives it.

use serde_json::{json, Value};

/// Hard ceiling the RPC applies to a single `getEvents` response.
pub const MAX_PAGE_LIMIT: usize = 10_000;
/// Page size we request by default.
pub const DEFAULT_PAGE_LIMIT: usize = 1_000;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum PollError {
    #[error(
        "cursor is at ledger {cursor_ledger} but RPC only retains from {oldest_ledger}; \
         {missed} ledgers were never ingested and must be backfilled from the chain"
    )]
    CursorExpired {
        cursor_ledger: u32,
        oldest_ledger: u32,
        missed: u32,
    },

    #[error(
        "start ledger {start_ledger} is older than RPC retention ({oldest_ledger}); \
         {missed} ledgers can no longer be fetched and must be backfilled from the chain"
    )]
    StartLedgerExpired {
        start_ledger: u32,
        oldest_ledger: u32,
        missed: u32,
    },

    #[error("malformed cursor: {0:?}")]
    BadCursor(String),

    #[error("RPC response missing `{0}`")]
    MissingField(&'static str),

    #[error("RPC returned an error: {0}")]
    Rpc(String),
}

/// One page of `getEvents` output.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EventPage {
    pub events: Vec<Value>,
    /// Cursor to resume from for the next page.
    pub cursor: String,
    pub latest_ledger: u32,
    pub oldest_ledger: u32,
}

impl EventPage {
    pub fn parse(response: &Value) -> Result<Self, PollError> {
        if let Some(err) = response.get("error") {
            // RPC rejects a startLedger below its retention window. Without
            // recognising it, the worker treats this as a transient failure
            // and retries the same doomed request forever.
            if let Some(expired) = start_ledger_expired(err) {
                return Err(expired);
            }
            return Err(PollError::Rpc(err.to_string()));
        }
        let result = response
            .get("result")
            .ok_or(PollError::MissingField("result"))?;

        let u32_field = |key: &'static str| -> Result<u32, PollError> {
            result
                .get(key)
                .and_then(Value::as_u64)
                .map(|v| v as u32)
                .ok_or(PollError::MissingField(key))
        };

        Ok(Self {
            events: result
                .get("events")
                .and_then(Value::as_array)
                .cloned()
                .ok_or(PollError::MissingField("events"))?,
            cursor: result
                .get("cursor")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .ok_or(PollError::MissingField("cursor"))?,
            latest_ledger: u32_field("latestLedger")?,
            oldest_ledger: u32_field("oldestLedger")?,
        })
    }
}

/// Whether the caller should immediately ask for another page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Progress {
    /// The page came back full. More events may exist behind it — poll again
    /// now, without waiting.
    MorePending,
    /// A short page: everything up to `latest_ledger` has been consumed.
    CaughtUp { latest_ledger: u32 },
}

/// Recognise RPC's "startLedger must be within the ledger range: A - B".
///
/// Matched on the message because the code is a generic -32600, shared with
/// every other malformed request.
fn start_ledger_expired(error: &Value) -> Option<PollError> {
    let message = error.get("message").and_then(Value::as_str)?;
    if !message.contains("startLedger must be within") {
        return None;
    }

    let (oldest, _) = message.rsplit_once(" - ")?;
    let oldest_ledger: u32 = oldest.rsplit(' ').next()?.parse().ok()?;

    Some(PollError::StartLedgerExpired {
        start_ledger: 0,
        oldest_ledger,
        missed: 0,
    })
}

/// Extract the ledger sequence a cursor points at.
///
/// Event ids are `<paging token>-<event index>`, where the paging token packs
/// the ledger into its high 32 bits.
pub fn cursor_ledger(cursor: &str) -> Result<u32, PollError> {
    let token = cursor.split('-').next().unwrap_or_default();
    token
        .parse::<u64>()
        .map(|t| (t >> 32) as u32)
        .map_err(|_| PollError::BadCursor(cursor.to_owned()))
}

/// Tracks where ingestion has reached for one subscription.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Poller {
    /// SAC contract ids to watch.
    token_contracts: Vec<String>,
    /// Resume point. `None` means start from `start_ledger`.
    cursor: Option<String>,
    start_ledger: u32,
    limit: usize,
}

impl Poller {
    /// Begin ingesting from a ledger (typically the vault's deploy ledger).
    pub fn from_ledger(token_contracts: Vec<String>, start_ledger: u32) -> Self {
        Self {
            token_contracts,
            cursor: None,
            start_ledger,
            limit: DEFAULT_PAGE_LIMIT,
        }
    }

    /// Resume from a cursor persisted by a previous run.
    pub fn resume(token_contracts: Vec<String>, cursor: impl Into<String>) -> Self {
        Self {
            token_contracts,
            cursor: Some(cursor.into()),
            start_ledger: 0,
            limit: DEFAULT_PAGE_LIMIT,
        }
    }

    pub fn with_limit(mut self, limit: usize) -> Self {
        self.limit = limit.clamp(1, MAX_PAGE_LIMIT);
        self
    }

    pub fn cursor(&self) -> Option<&str> {
        self.cursor.as_deref()
    }

    pub fn limit(&self) -> usize {
        self.limit
    }

    /// Ledger this poller would start from, when it has no cursor yet.
    pub fn start_ledger(&self) -> u32 {
        self.start_ledger
    }

    /// The JSON-RPC request for the next page.
    ///
    /// `startLedger` and a pagination cursor are mutually exclusive: RPC
    /// rejects a request carrying both.
    pub fn next_request(&self) -> Value {
        let mut pagination = json!({ "limit": self.limit });
        let mut params = json!({
            "filters": [{
                "type": "contract",
                "contractIds": self.token_contracts,
            }],
            "xdrFormat": "json",
        });

        match &self.cursor {
            Some(cursor) => {
                pagination["cursor"] = json!(cursor);
            }
            None => {
                params["startLedger"] = json!(self.start_ledger);
            }
        }
        params["pagination"] = pagination;

        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "getEvents",
            "params": params,
        })
    }

    /// Consume a page: validate retention, advance the cursor, and report
    /// whether more pages are pending.
    pub fn advance(&mut self, page: &EventPage) -> Result<Progress, PollError> {
        if let Some(cursor) = &self.cursor {
            let at = cursor_ledger(cursor)?;
            if at < page.oldest_ledger {
                return Err(PollError::CursorExpired {
                    cursor_ledger: at,
                    oldest_ledger: page.oldest_ledger,
                    missed: page.oldest_ledger.saturating_sub(at),
                });
            }
        }

        // Prefer the last event's id: the envelope cursor can point past the
        // final event we actually received.
        let next = page
            .events
            .last()
            .and_then(|e| e.get("id"))
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| page.cursor.clone());
        self.cursor = Some(next);

        // A full page means the server had at least this many to give. There
        // is no flag for "more remain", so fullness is the only signal.
        if page.events.len() >= self.limit {
            Ok(Progress::MorePending)
        } else {
            Ok(Progress::CaughtUp {
                latest_ledger: page.latest_ledger,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAC: &str = "CDLZFC3SYJYDZT7K67VZ75HPJVIEUVNIXF47ZG2FB2RMQQVU2HHGCYSC";

    fn poller() -> Poller {
        Poller::from_ledger(vec![SAC.to_owned()], 6_269_343).with_limit(3)
    }

    fn page(ids: &[&str], latest: u32, oldest: u32) -> EventPage {
        EventPage {
            events: ids.iter().map(|id| json!({ "id": id })).collect(),
            cursor: "0026926696166850559-4294967295".to_owned(),
            latest_ledger: latest,
            oldest_ledger: oldest,
        }
    }

    #[test]
    fn reads_the_ledger_out_of_a_real_cursor() {
        // Captured from testnet: this event was in ledger 6269343.
        assert_eq!(cursor_ledger("0026926623152455680-0000000000").unwrap(), 6_269_343);
        assert_eq!(cursor_ledger("0026926653217275904-0000000000").unwrap(), 6_269_350);
    }

    #[test]
    fn rejects_a_malformed_cursor() {
        assert!(matches!(cursor_ledger("not-a-cursor"), Err(PollError::BadCursor(_))));
        assert!(matches!(cursor_ledger(""), Err(PollError::BadCursor(_))));
    }

    #[test]
    fn parses_a_real_response_envelope() {
        let response = json!({"result": {
            "events": [],
            "cursor": "0026926696166850559-4294967295",
            "latestLedger": 6_269_361,
            "oldestLedger": 6_148_402,
            "latestLedgerCloseTime": "1797370458",
        }});

        let page = EventPage::parse(&response).unwrap();
        assert_eq!(page.latest_ledger, 6_269_361);
        assert_eq!(page.oldest_ledger, 6_148_402);
    }

    #[test]
    fn recognises_an_expired_start_ledger() {
        // Verbatim from testnet RPC when a vault's deploy ledger aged out.
        let response = json!({"error": {
            "code": -32600,
            "message": "startLedger must be within the ledger range: 6248770 - 6369729",
        }});

        match EventPage::parse(&response) {
            Err(PollError::StartLedgerExpired { oldest_ledger, .. }) => {
                assert_eq!(oldest_ledger, 6_248_770);
            }
            other => panic!("expected StartLedgerExpired, got {other:?}"),
        }
    }

    #[test]
    fn other_rpc_errors_are_not_mistaken_for_expiry() {
        // Shares the -32600 code, so matching on the code alone would be wrong.
        let response = json!({"error": {
            "code": -32600,
            "message": "filters must not be empty",
        }});

        assert!(matches!(EventPage::parse(&response), Err(PollError::Rpc(_))));
    }

    #[test]
    fn surfaces_rpc_errors() {
        let response = json!({"error": {"code": -32600, "message": "invalid request"}});
        assert!(matches!(EventPage::parse(&response), Err(PollError::Rpc(_))));
    }

    #[test]
    fn first_request_uses_start_ledger_and_no_cursor() {
        let req = poller().next_request();
        let params = &req["params"];

        assert_eq!(params["startLedger"], json!(6_269_343));
        assert!(params["pagination"].get("cursor").is_none());
        assert_eq!(params["pagination"]["limit"], json!(3));
        assert_eq!(params["filters"][0]["contractIds"][0], json!(SAC));
    }

    #[test]
    fn later_requests_use_the_cursor_and_drop_start_ledger() {
        // RPC rejects a request carrying both.
        let mut p = poller();
        p.advance(&page(&["0026926623152455680-0000000000"], 6_269_361, 6_148_402))
            .unwrap();

        let params = &p.next_request()["params"];
        assert!(params.get("startLedger").is_none());
        assert_eq!(
            params["pagination"]["cursor"],
            json!("0026926623152455680-0000000000")
        );
    }

    #[test]
    fn a_full_page_always_means_more_pending() {
        // The truncation trap: three events at limit 3 is NOT the end.
        let mut p = poller();
        let progress = p
            .advance(&page(&["a-0", "b-0", "0026926623152455680-0000000000"], 6_269_361, 6_148_402))
            .unwrap();

        assert_eq!(progress, Progress::MorePending);
    }

    #[test]
    fn a_short_page_means_caught_up() {
        let mut p = poller();
        let progress = p
            .advance(&page(&["0026926623152455680-0000000000"], 6_269_361, 6_148_402))
            .unwrap();

        assert_eq!(progress, Progress::CaughtUp { latest_ledger: 6_269_361 });
    }

    #[test]
    fn an_empty_page_means_caught_up_and_keeps_a_usable_cursor() {
        let mut p = poller();
        p.advance(&page(&["0026926623152455680-0000000000"], 6_269_361, 6_148_402))
            .unwrap();
        let before = p.cursor().unwrap().to_owned();

        let progress = p.advance(&page(&[], 6_269_361, 6_148_402)).unwrap();

        assert!(matches!(progress, Progress::CaughtUp { .. }));
        assert!(p.cursor().is_some());
        assert_ne!(p.cursor().unwrap(), ""); // never regresses to nothing
        assert_ne!(before, ""); // sanity
    }

    #[test]
    fn cursor_advances_to_the_last_event_in_the_page() {
        let mut p = poller();
        p.advance(&page(
            &[
                "0026926623152455680-0000000000",
                "0026926644627283968-0000000000",
                "0026926653217275904-0000000000",
            ],
            6_269_361,
            6_148_402,
        ))
        .unwrap();

        assert_eq!(p.cursor(), Some("0026926653217275904-0000000000"));
    }

    #[test]
    fn an_expired_cursor_is_a_loud_error_not_a_silent_skip() {
        // Worker was down past the retention window.
        let mut p = Poller::resume(vec![SAC.to_owned()], "0026926623152455680-0000000000");

        let err = p
            .advance(&page(&[], 6_400_000, 6_300_000))
            .unwrap_err();

        match err {
            PollError::CursorExpired { cursor_ledger, oldest_ledger, missed } => {
                assert_eq!(cursor_ledger, 6_269_343);
                assert_eq!(oldest_ledger, 6_300_000);
                assert_eq!(missed, 30_657);
            }
            other => panic!("expected CursorExpired, got {other:?}"),
        }
    }

    #[test]
    fn a_cursor_inside_the_window_is_fine() {
        let mut p = Poller::resume(vec![SAC.to_owned()], "0026926623152455680-0000000000");
        assert!(p.advance(&page(&[], 6_269_361, 6_148_402)).is_ok());
    }

    #[test]
    fn limit_is_clamped_to_the_rpc_ceiling() {
        assert_eq!(poller().with_limit(0).limit(), 1);
        assert_eq!(poller().with_limit(99_999).limit(), MAX_PAGE_LIMIT);
    }

    #[test]
    fn draining_a_busy_range_takes_every_page() {
        // Simulates the spike failure: pages keep coming back full.
        let mut p = poller();
        let mut pages = 0;

        loop {
            let full = page(&["a-0", "b-0", "0026926623152455680-0000000000"], 6_269_361, 6_148_402);
            let short = page(&["0026926653217275904-0000000000"], 6_269_361, 6_148_402);

            pages += 1;
            let progress = if pages < 4 { p.advance(&full) } else { p.advance(&short) }.unwrap();

            if let Progress::CaughtUp { .. } = progress {
                break;
            }
            assert!(pages < 100, "poller failed to terminate");
        }

        assert_eq!(pages, 4, "must consume all three full pages, then the short one");
    }
}
