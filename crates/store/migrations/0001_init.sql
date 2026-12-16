-- Root: merchants, vaults, customers, and the deposits credited to them.

create extension if not exists pgcrypto;

create table merchants (
    id            uuid primary key default gen_random_uuid(),
    email         text        not null unique,
    password_hash text        not null,
    created_at    timestamptz not null default now()
);

-- A merchant's single on-chain contract. Every customer of this merchant is
-- addressed as W(contract_address, mux_id), so there is exactly one row here
-- no matter how many customers exist.
create table vaults (
    id               uuid primary key default gen_random_uuid(),
    merchant_id      uuid        not null references merchants (id) on delete cascade,
    contract_address text        not null unique,
    network          text        not null default 'testnet',
    label            text,
    -- Ledger the contract was deployed in: where ingestion starts.
    start_ledger     integer     not null,
    -- Monotonic allocator for customer mux ids. Never reused, never reset:
    -- a recycled id would credit one customer's deposit to another.
    next_mux_id      bigint      not null default 1,
    created_at       timestamptz not null default now(),

    constraint vaults_next_mux_id_positive check (next_mux_id > 0)
);

create index vaults_merchant_idx on vaults (merchant_id);

create table customers (
    id              uuid primary key default gen_random_uuid(),
    vault_id        uuid        not null references vaults (id) on delete cascade,
    -- numeric(20,0) rather than bigint: mux ids are u64 and the top half of
    -- that range does not fit in a signed 64-bit column.
    mux_id          numeric(20, 0) not null,
    -- The merchant's own identifier for this customer.
    reference       text,
    -- Cached W... address. Derivable from vault + mux_id, stored so the API
    -- never has to recompute it and so a derivation change is detectable.
    deposit_address text        not null,
    created_at      timestamptz not null default now(),

    constraint customers_mux_id_range check (mux_id >= 0 and mux_id <= 18446744073709551615),
    unique (vault_id, mux_id),
    unique (vault_id, reference)
);

create index customers_vault_idx on customers (vault_id);
create unique index customers_deposit_address_idx on customers (deposit_address);

create table deposits (
    id            uuid primary key default gen_random_uuid(),
    vault_id      uuid        not null references vaults (id) on delete cascade,
    -- Null when the payment went to the bare vault address, or to a mux id we
    -- never issued. The money is real either way and must still be recorded.
    customer_id   uuid        references customers (id) on delete set null,
    -- What the chain actually reported, independent of whether we know them.
    mux_id        numeric(20, 0),
    -- RPC event id. Unique, so replaying a cursor after a crash cannot
    -- double-credit: idempotency is enforced here, not in application code.
    event_cursor  text        not null unique,
    tx_hash       text        not null,
    ledger        integer     not null,
    closed_at     timestamptz not null,
    -- Token contract (the SAC) and its SEP-0011 asset name.
    token         text        not null,
    asset         text        not null,
    -- numeric(39,0) spans the full i128 range Soroban amounts use.
    amount        numeric(39, 0) not null,
    from_address  text        not null,
    created_at    timestamptz not null default now(),

    constraint deposits_amount_positive check (amount > 0)
);

create index deposits_vault_ledger_idx on deposits (vault_id, ledger desc, event_cursor desc);
create index deposits_customer_idx on deposits (customer_id) where customer_id is not null;
create index deposits_unattributed_idx on deposits (vault_id) where customer_id is null;

-- Resume point for the ingest worker, one row per vault.
create table ingest_cursors (
    vault_id    uuid primary key references vaults (id) on delete cascade,
    cursor      text        not null,
    last_ledger integer,
    updated_at  timestamptz not null default now()
);
