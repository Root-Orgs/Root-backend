-- Money leaving a vault.
--
-- Recorded from the chain, not from whoever initiated it. An admin withdrawal
-- appears in the same event stream the ingest worker already reads, with the
-- vault as the sender, so nothing has to be trusted to report it — and a
-- withdrawal made outside Root entirely is still accounted for.

create table withdrawals (
    id           uuid primary key default gen_random_uuid(),
    vault_id     uuid        not null references vaults (id) on delete cascade,

    -- RPC event id. Same idempotency guarantee as deposits: a worker
    -- replaying a cursor after a crash must not debit the vault twice.
    event_cursor text        not null unique,
    tx_hash      text        not null,
    ledger       integer     not null,
    closed_at    timestamptz not null,

    token        text        not null,
    asset        text        not null,
    amount       numeric(39, 0) not null,
    -- Destination as the chain reported it, already de-muxed to its base
    -- address. May be an account or another contract.
    to_address   text        not null,

    created_at   timestamptz not null default now(),

    constraint withdrawals_amount_positive check (amount > 0)
);

create index withdrawals_vault_ledger_idx
    on withdrawals (vault_id, ledger desc, event_cursor desc);
