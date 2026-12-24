# Root

**One contract. A million deposit addresses.**

Root is Stellar deposit infrastructure. A business gives every customer their
own deposit address, and Root tells them who paid — without creating an
account per customer, funding a reserve, or sweeping anything.

It is built on [CAP-84 muxed contract addresses](https://github.com/stellar/stellar-protocol/pull/2020),
which shipped in **Protocol 30** in November 2026.

---

## The idea

A payment platform settling on Stellar traditionally needs one account per
customer: each costs a 1 XLM reserve, a creation transaction, and a sweep to
consolidate funds. The alternative — one shared address plus a memo — breaks
whenever a sender forgets the memo, which they do constantly.

CAP-84 gives a contract address a 64-bit companion id, encoded into a single
strkey beginning with `W`:

```
WCZ6FN53ENFUHGGOC7NP65YRYKB7NO45C47DTQLJUYVX5KNRHTDWIAAAAAAAAAAAAH43K
└──────────────── one contract address ─────────────────┘└─ customer ─┘
```

Every customer gets one. Payments to all of them land in the **same** contract
balance, already consolidated, and the Stellar Asset Contract reports which
customer paid in the transfer event's `to_muxed_id` field.

So: no account per customer, no reserve, no sweep transaction, and nothing for
the sender to remember. Issuing the millionth address costs exactly what the
first one did — it is a local derivation, not a transaction.

---

## What Root is, and is not

**Is:** deposit infrastructure. Issue addresses, detect payments on-chain,
attribute them to customers, report balances, notify your backend.

**Is not:** a wallet. Withdrawals are signed by the merchant, not by Root,
and there is no per-customer debit or double-entry ledger. See
[Known gaps](#known-gaps) — they are listed plainly rather than implied away.

**Custody:** funds pool in one contract that *you* control. Root deploys the
contract and pays the fee, but your address is its admin and Root cannot move
a single stroop. Per-customer balances are Root's bookkeeping, not an on-chain
entitlement — see [Custody model](#custody-model).

---

## Quickstart

Requires Rust 1.84+, Docker (or any Postgres 14+), and a funded Stellar
testnet account.

```bash
# 1. Database
docker run -d --name root-db -e POSTGRES_PASSWORD=postgres -p 5432:5432 postgres:17
createdb -h localhost -U postgres root_dev

# 2. Config
cp .env.example .env     # then edit DEPLOYER_SECRET and JWT_SECRET

# 3. Run — migrations apply on boot
cargo run -p root-server
```

The whole thing then runs end to end:

```bash
./scripts/demo.sh
```

That script signs up, deploys a vault, issues two customer addresses, pays one
of them on testnet, and waits for the deposit to be credited. It needs the
`stellar` CLI and a funded key; see the script header.

---

## Lifecycle of a deposit

```
 1. Merchant connects their wallet; Root deploys their vault contract.
      POST /v1/vaults/deploy  →  C… address, admin = merchant
 ────────────────────────────────────────────────────────────────────
 2. Merchant's backend issues a customer an address.
      POST /v1/vaults/{id}/customers  →  W… address      (local, free)
 ────────────────────────────────────────────────────────────────────
 3. Customer pays it from any wallet. No memo, nothing to remember.
      Funds land in the vault's pooled balance.
      The contract is NOT invoked — the SAC just moves a balance entry.
 ────────────────────────────────────────────────────────────────────
 4. The ingest worker polls Soroban RPC for transfer events,
      reads to_muxed_id, and attributes the payment to that customer.
 ────────────────────────────────────────────────────────────────────
 5. The deposit is written, keyed by the RPC event id — so replaying a
      cursor after a crash cannot credit it twice.
 ────────────────────────────────────────────────────────────────────
 6. A signed webhook fires. The merchant credits their own ledger.
```

Observed latency, end to end: **6–12 seconds** — ledger close (~5s), worker
poll (≤5s), dispatch (≤2s).

---

## API

Two credential types. Humans use a dashboard JWT from `/v1/auth/login`.
Servers use an **API key** created in the dashboard, which does not expire:

```
Authorization: Bearer rk_test_b43165ccbbaaeb…
```

Keys are scoped `read` or `write`, and can be pinned to a single vault. A read
key is refused on every mutating route. A key can never create or revoke
another key — that is dashboard-only, so one leaked credential cannot renew
itself or lock out its owner.

### Vaults

| | |
|---|---|
| `POST /v1/vaults/deploy` | Deploy a vault; `{admin_address, label}`. Returns the contract and its exact deploy ledger. |
| `POST /v1/vaults` | Register a contract you deployed yourself. |
| `GET /v1/vaults` | List your vaults. |
| `GET /v1/vaults/{id}` | One vault. |

### Customers and deposit addresses

```bash
curl -X POST $ROOT/v1/vaults/$VAULT/customers \
  -H "authorization: Bearer $KEY" \
  -H 'content-type: application/json' \
  -d '{"reference":"alice"}'
```
```json
{
  "id": "356885c8-…",
  "mux_id": 1,
  "reference": "alice",
  "deposit_address": "WCZ6FN53ENFUHGGOC7NP65YRYKB7NO45C47DTQLJUYVX5KNRHTDWIAAAAAAAAAAAAH43K"
}
```

`GET /v1/vaults/{id}/customers` lists them all.

### Reporting

| | |
|---|---|
| `GET /v1/vaults/{id}/balances?asset=native` | Per-customer totals and the vault total. |
| `GET /v1/vaults/{id}/deposits?limit=50` | Deposit feed with tx hashes. |
| `GET /v1/vaults/{id}/withdrawals?limit=50` | Withdrawals, read from the chain rather than reported. |
| `GET /v1/vaults/{id}/reconciliation?asset=native` | Credited total vs the contract's real on-chain balance, and the drift between them. |

Amounts are **JSON strings**, not numbers. Stellar amounts are `i128` with 7
decimal places; a JSON number silently rounds past 2⁵³, which for 7-decimal
amounts starts corrupting balances around 900 million units.

### Webhooks

`POST /v1/vaults/{id}/webhooks` with `{"url":"https://…"}` returns a signing
secret **once**. Each delivery carries:

```
Root-Signature: t=1797369868,v1=9f86d081884c7d65…
```

where `v1` is `HMAC-SHA256(secret, "<t>.<raw body>")`. Verify it like this:

```python
import hashlib, hmac, time

def verify(secret, header, body, tolerance=300):
    parts = dict(p.split("=", 1) for p in header.split(",") if "=" in p)
    t, v1 = parts["t"], parts["v1"]
    if abs(int(time.time()) - int(t)) > tolerance:
        return False                      # replay
    expected = hmac.new(secret.encode(), f"{t}.{body}".encode(), hashlib.sha256).hexdigest()
    return hmac.compare_digest(expected, v1)
```

The timestamp is **inside** the MAC, so a captured delivery cannot be replayed
by editing `t`. Compare in constant time — a short-circuiting `==` on a MAC
leaks the matching prefix length.

Delivery retries on 429 and 5xx with backoff (5s → 30s → 2m → 10m → 30m → 1h),
stops immediately on 4xx, and never fires twice for the same deposit.

### API keys

| | |
|---|---|
| `POST /v1/api-keys` | `{name, scope, vault_id}`. Secret returned once. |
| `GET /v1/api-keys` | List, with `last_used_at`. |
| `DELETE /v1/api-keys/{id}` | Revoke; effective immediately. |

---

## Architecture

A Cargo workspace. The contract is a separate workspace under `contracts/`.

| Crate | Responsibility |
|---|---|
| [`contracts/vault`](contracts/vault) | Soroban contract: custody and admin-authorised withdrawal |
| [`crates/mux`](crates/mux) | CAP-84 `W…` derivation, decoding, attribution |
| [`crates/ingest`](crates/ingest) | RPC polling, event parsing, crediting |
| [`crates/store`](crates/store) | Postgres: merchants, vaults, customers, deposits, keys |
| [`crates/worker`](crates/worker) | Ingest loop and webhook dispatch |
| [`crates/webhooks`](crates/webhooks) | HMAC signing and delivery |
| [`crates/deployer`](crates/deployer) | Server-side vault deployment |
| [`crates/api`](crates/api) | REST API |
| [`bin/server`](bin/server) | Composes API + worker + dispatcher |

### Reconciliation

`GET /v1/vaults/{id}/reconciliation` answers the only question that matters
for a ledger holding other people's money: does it agree with the chain?

```jsonc
{
  "credited":  "30000000",   // what Root's books say
  "on_chain":  "20000000",   // what the contract actually holds
  "drift":     "-10000000",
  "in_sync":   false,
  "explanation": "Root credited more than the chain holds. Funds have been
                  withdrawn from the contract directly; Root's ledger does
                  not decrement on withdrawal."
}
```

The on-chain figure is read straight from the Stellar Asset Contract's balance
ledger entry — a keyless read, so this works on a deployment with no
`DEPLOYER_SECRET` and never needs an account to sign or pay with.

A positive drift means deposits are still being ingested, or money arrived
outside a customer address. A negative drift means funds left the contract.

### Three things that are easy to get wrong

**A full page of events means more remain.** `getEvents` caps each response
and gives no "more" flag. During this project's feasibility spike, a
60-ledger query returned 200 events, none of them ours, and no error. Treating
fullness as the end of a range drops every deposit behind it.

**Credits commit before the cursor moves.** A crash in between replays a range
already written — absorbed by a unique constraint on the RPC event id. The
reverse order would advance past deposits that were never recorded, and
nothing downstream would notice.

**A cursor can age out.** RPC keeps roughly a week of events. A worker down
longer resumes from a cursor the server discarded. Root stalls that vault
loudly rather than skipping to the tip and leaving a silent hole.

---

## Custody model

Be clear-eyed about this; it follows from CAP-84 rather than from a shortcut.

A payment to `W(vault, id)` **never invokes the vault contract**. The SAC moves
a balance entry and emits an event; there is no receive hook. Therefore:

- On-chain the vault holds **one pooled balance**. The chain has no idea your
  customers exist.
- Per-customer balances are Root's **bookkeeping**, not an on-chain
  entitlement. The contract cannot enforce "Alice may withdraw only her 6 XLM".
- The deposit path is **custodial** with respect to the vault admin.

What Root *cannot* do is move your money. The vault's constructor sets your
address as admin, and `withdraw` requires `admin.require_auth()`. Verified on
testnet — Root's own deployer key, attempting to withdraw from a funded vault:

```
error: Missing signing key for account GAIH3ULL…
vault balance after: 10000000  (unchanged)
```

A compromise of Root's deployer key wastes XLM on deployments. It does not move
one unit of anyone's funds.

---

## Verified on testnet

Nothing in this repository is mocked at the boundary. Protocol 30, testnet:

- **Deposit attribution** — three customers paid, one contract address,
  45,000,000 stroops consolidated; credited totals reconcile exactly to the
  balance the contract reports.
- **No truncation** — draining from a busy ledger range at the page size that
  silently truncated during the spike recovers all deposits.
- **Idempotency** — re-draining the same range leaves the total unchanged.
- **Webhooks** — a Python receiver written independently against the spec
  above verified a real delivery (`signature=ok`), exactly once.
- **Deployment** — a vault deployed through the API, admin confirmed as the
  merchant, withdrawal by Root's key refused.

The ingest test fixtures in [`crates/ingest/tests/fixtures`](crates/ingest/tests/fixtures)
are events captured verbatim from RPC, so they cannot drift from what the
network actually emits.

```
 97 backend tests   (72 offline, 25 network/DB-gated)
  9 contract tests
 12 dashboard tests
```

Gated tests are `#[ignore]`d so a fresh clone passes `cargo test` with no
database and no network.

---

## Known gaps

Honest list of what a production deployment still needs.

**Server-initiated payouts.** Root cannot send money and deliberately holds no
key that could. Withdrawals are signed by the merchant's own wallet in the
dashboard, or by invoking `withdraw` on the contract with any tooling. A
platform that wants to pay out programmatically would need its own signer; Root
will record the result either way, because the worker reads it from the chain.

**Ledger integrity.** Deposits and withdrawals are both recorded, so a vault's
balance follows the chain in each direction. What is still missing is the
customer-level debit side: a withdrawal draws on the pool, so per-customer
figures remain *received* rather than a spendable balance. No holds, no
internal transfers, no double-entry.

**Operations.** No rate limiting, no per-vault asset configuration, no admin
key custody story (HSM/multisig), no compliance hooks.

---

## Configuration

| Variable | Default | Notes |
|---|---|---|
| `DATABASE_URL` | — | required |
| `JWT_SECRET` | — | required, ≥32 chars; the server refuses to boot otherwise |
| `BIND_ADDR` | `0.0.0.0:8080` | |
| `SOROBAN_RPC_URL` | testnet | |
| `STELLAR_NETWORK` | `testnet` | `public` switches API keys to `rk_live_` |
| `STELLAR_NETWORK_PASSPHRASE` | testnet | must match the network |
| `DEPOSIT_TOKENS` | *(empty)* | SAC addresses to credit. **Empty credits any token**, including ones an attacker mints for free. |
| `DEPLOYER_SECRET` | *(unset)* | funds vault deployments. Unset → `/v1/vaults/deploy` returns 501 and merchants register their own contract. |
| `POLL_INTERVAL_SECS` | `5` | |

## Development

```bash
cargo test --workspace          # offline
cargo clippy --workspace --all-targets
(cd contracts/vault && cargo test)

# gated suites
DATABASE_URL=… cargo test -p root-store -- --ignored
DATABASE_URL=… cargo test -p root-worker --test end_to_end -- --ignored
```

Queries are built at runtime rather than with `sqlx::query!`, so the workspace
compiles with no database and no offline cache.

## License

MIT
