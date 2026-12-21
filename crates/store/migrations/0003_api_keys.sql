-- Machine credentials for server-to-server integration.
--
-- Dashboard JWTs are for humans: they come from a password and expire in
-- hours. A fintech's backend needs a credential it can hold indefinitely,
-- scope, rotate and revoke without touching anyone's password.

create table api_keys (
    id           uuid primary key default gen_random_uuid(),
    merchant_id  uuid        not null references merchants (id) on delete cascade,

    -- SHA-256 of the full key. Argon2 is deliberately NOT used here: these
    -- are 256 bits of random, so there is no dictionary to slow down, and a
    -- memory-hard hash on every single API request would add latency to the
    -- hot path for no security gain. Passwords are the opposite case.
    key_hash     text        not null unique,

    -- Leading characters, stored in clear, so a merchant can tell their keys
    -- apart in the dashboard without us being able to reconstruct one.
    key_prefix   text        not null,

    name         text,
    -- Null means the key reaches every vault this merchant owns.
    vault_id     uuid        references vaults (id) on delete cascade,
    -- 'read' or 'write'. Issuing a read-only key for a reporting service is
    -- the difference between a leaked credential exposing data and it
    -- minting deposit addresses.
    scope        text        not null default 'write',

    last_used_at timestamptz,
    revoked_at   timestamptz,
    created_at   timestamptz not null default now(),

    constraint api_keys_scope_valid check (scope in ('read', 'write'))
);

create index api_keys_merchant_idx on api_keys (merchant_id);
-- Resolution happens on every authenticated request, so it must be an index
-- hit on the hash alone.
create index api_keys_active_idx on api_keys (key_hash) where revoked_at is null;
