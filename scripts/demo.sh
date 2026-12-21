#!/usr/bin/env bash
#
# Root end-to-end demo, against Stellar testnet.
#
# Signs up a merchant, deploys their vault, issues two customer deposit
# addresses, pays one of them for real, and waits for the deposit to be
# attributed to the right customer.
#
# Requires:
#   - a running Root server            (cargo run -p root-server)
#   - the stellar CLI v30+             https://github.com/stellar/stellar-cli
#   - a funded testnet key, as an identity named $PAYER (default: root-demo;
#     created and funded automatically if missing)
#
# Usage:
#   ./scripts/demo.sh
#   ROOT_API=http://localhost:8080 ./scripts/demo.sh

set -euo pipefail

ROOT_API="${ROOT_API:-http://localhost:8080}"
NETWORK="${NETWORK:-testnet}"
PAYER="${PAYER:-root-demo}"
# Native XLM Stellar Asset Contract on testnet.
SAC="${SAC:-CDLZFC3SYJYDZT7K67VZ75HPJVIEUVNIXF47ZG2FB2RMQQVU2HHGCYSC}"

bold() { printf '\033[1m%s\033[0m\n' "$1"; }
step() { printf '\n\033[1;32m==>\033[0m \033[1m%s\033[0m\n' "$1"; }
fail() { printf '\033[1;31mx\033[0m %s\n' "$1" >&2; exit 1; }

jqp() { python3 -c "import sys,json;d=json.load(sys.stdin);print($1)"; }

# ---------------------------------------------------------------- preflight

command -v stellar >/dev/null || fail "stellar CLI not found: https://github.com/stellar/stellar-cli"
command -v curl    >/dev/null || fail "curl not found"
command -v python3 >/dev/null || fail "python3 not found"

curl -fsS --max-time 5 "$ROOT_API/health" >/dev/null \
  || fail "Root is not answering at $ROOT_API — start it with: cargo run -p root-server"

if ! stellar keys address "$PAYER" >/dev/null 2>&1; then
  step "Creating and funding a testnet payer identity ($PAYER)"
  stellar keys generate "$PAYER" --network "$NETWORK" --fund >/dev/null
fi
PAYER_ADDRESS="$(stellar keys address "$PAYER")"
bold "Payer: $PAYER_ADDRESS"

# ------------------------------------------------------------------- signup

step "1/6  Signing up a merchant"
EMAIL="demo-$RANDOM@root.test"
JWT="$(curl -fsS -X POST "$ROOT_API/v1/auth/signup" \
  -H 'content-type: application/json' \
  -d "{\"email\":\"$EMAIL\",\"password\":\"demo-password-123\"}" | jqp "d['token']")"
echo "    $EMAIL"

# ------------------------------------------------------------------ api key

step "2/6  Creating an API key (what a fintech's backend would hold)"
KEY="$(curl -fsS -X POST "$ROOT_API/v1/api-keys" \
  -H "authorization: Bearer $JWT" -H 'content-type: application/json' \
  -d '{"name":"demo-backend","scope":"write"}' | jqp "d['secret']")"
echo "    ${KEY:0:22}…"

# ------------------------------------------------------------------- deploy

step "3/6  Deploying the merchant's vault (Root pays; merchant is admin)"
echo "    this takes a few seconds…"
DEPLOY="$(curl -fsS --max-time 180 -X POST "$ROOT_API/v1/vaults/deploy" \
  -H "authorization: Bearer $JWT" -H 'content-type: application/json' \
  -d "{\"admin_address\":\"$PAYER_ADDRESS\",\"label\":\"demo\"}")" \
  || fail "deploy failed — is DEPLOYER_SECRET set and funded?"

VAULT_ID="$(echo "$DEPLOY"   | jqp "d['id']")"
CONTRACT="$(echo "$DEPLOY"   | jqp "d['contract_address']")"
LEDGER="$(echo "$DEPLOY"     | jqp "d['start_ledger']")"
bold "    contract: $CONTRACT"
echo "    ledger:   $LEDGER  (read from the deployment, never typed)"
echo "    admin:    $PAYER_ADDRESS"

# ---------------------------------------------------------------- customers

step "4/6  Issuing two customer deposit addresses"
issue() {
  curl -fsS -X POST "$ROOT_API/v1/vaults/$VAULT_ID/customers" \
    -H "authorization: Bearer $KEY" -H 'content-type: application/json' \
    -d "{\"reference\":\"$1\"}" | jqp "d['deposit_address']"
}
ALICE="$(issue alice)"
BOB="$(issue bob)"
echo "    alice  $ALICE"
echo "    bob    $BOB"
echo
echo "    Both derive from the one contract above — same prefix, different tail."
echo "    Neither cost a transaction."

# ------------------------------------------------------------------ payment

step "5/6  Paying alice 4.2 XLM on testnet"
stellar contract invoke --id "$SAC" --source "$PAYER" --network "$NETWORK" \
  -- transfer --from "$PAYER_ADDRESS" --to "$ALICE" --amount 42000000 >/dev/null 2>&1 \
  || fail "payment failed — is $PAYER funded?"
echo "    sent"

# ------------------------------------------------------------------ ingest

step "6/6  Waiting for Root to detect and attribute it"
for attempt in $(seq 1 30); do
  BALANCES="$(curl -fsS "$ROOT_API/v1/vaults/$VAULT_ID/balances" \
    -H "authorization: Bearer $KEY")"
  TOTAL="$(echo "$BALANCES" | jqp "d['vault_total']")"

  if [ "$TOTAL" != "0" ]; then
    echo
    echo "$BALANCES" | python3 -c "
import sys, json

def amount(stroops):
    # Trim the trailing zeros of the 7-decimal amount, not the line around it.
    return f'{int(stroops) / 1e7:.7f}'.rstrip('0').rstrip('.')

d = json.load(sys.stdin)
print(f\"    vault total: {amount(d['vault_total'])} {d['asset']}\")
for c in d['customers']:
    print(f\"    customer mux {c['mux_id']}: {amount(c['balance'])}\")
"
    echo
    curl -fsS "$ROOT_API/v1/vaults/$VAULT_ID/deposits" -H "authorization: Bearer $KEY" \
      | python3 -c "
import sys, json
for x in json.load(sys.stdin):
    print(f\"    ledger {x['ledger']}  mux {x['mux_id']}  tx {x['tx_hash'][:16]}…\")
"
    step "Done"
    echo "    One contract. Two customers. Attribution with no sweep and no memo."
    echo
    echo "    Dashboard:  http://localhost:3000"
    echo "    Explorer:   https://stellar.expert/explorer/testnet/contract/$CONTRACT"
    exit 0
  fi
  printf '    waiting… (%d/30)\r' "$attempt"
  sleep 4
done

fail "no deposit detected after 2 minutes — check the server log"
