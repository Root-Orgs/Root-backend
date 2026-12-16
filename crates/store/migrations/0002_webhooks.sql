-- Outbound deposit notifications.

create table webhooks (
    id         uuid primary key default gen_random_uuid(),
    vault_id   uuid        not null references vaults (id) on delete cascade,
    url        text        not null,
    -- Shared secret for the HMAC signature. Returned to the merchant once at
    -- creation and never again.
    secret     text        not null,
    active     boolean     not null default true,
    created_at timestamptz not null default now(),

    unique (vault_id, url)
);

create index webhooks_vault_idx on webhooks (vault_id) where active;

create table webhook_deliveries (
    id            uuid primary key default gen_random_uuid(),
    webhook_id    uuid        not null references webhooks (id) on delete cascade,
    deposit_id    uuid        not null references deposits (id) on delete cascade,
    -- pending | delivered | failed
    status        text        not null default 'pending',
    attempts      integer     not null default 0,
    last_status   integer,
    last_error    text,
    next_attempt  timestamptz not null default now(),
    delivered_at  timestamptz,
    created_at    timestamptz not null default now(),

    -- One delivery row per (webhook, deposit). A deposit re-read from the
    -- chain after a crash must not fire a second notification: merchants
    -- credit accounts off these, and a duplicate is a double credit.
    unique (webhook_id, deposit_id),

    constraint webhook_deliveries_status_valid
        check (status in ('pending', 'delivered', 'failed'))
);

create index webhook_deliveries_due_idx
    on webhook_deliveries (next_attempt)
    where status = 'pending';
