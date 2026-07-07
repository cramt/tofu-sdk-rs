#!/usr/bin/env bash
# Live end-to-end proof for `cloudflare_dns_record`: apply real records against a
# real Cloudflare zone, then assert the *second* plan is empty. An empty second
# plan is the whole thesis — it means the server's normalization (IPv6
# compression, hostname case/trailing-dot, echoed `settings`) did NOT produce a
# perpetual diff, which is exactly where Cloudflare's own provider fails.
#
# Requires (all from a scoped "Edit zone DNS" token, NOT a Global API Key):
#   CLOUDFLARE_API_TOKEN   the scoped bearer token
#   CF_ZONE_ID             the target zone's ID
#   CF_ZONE_NAME           the zone's name, e.g. cramt.dk  (used to build FQDNs)
#
# Run inside the dev shell:  nix develop --command bash crates/example-cloudflare/tests/live_e2e.sh
set -euo pipefail

: "${CLOUDFLARE_API_TOKEN:?set CLOUDFLARE_API_TOKEN to a scoped Edit-zone-DNS token}"
: "${CF_ZONE_ID:?set CF_ZONE_ID to the target zone id}"
: "${CF_ZONE_NAME:?set CF_ZONE_NAME to the zone name, e.g. cramt.dk}"

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)"
cd "$REPO_ROOT"

echo "==> building terraform-provider-cloudflare"
cargo build -p example-cloudflare

DIR="$(mktemp -d)"
cleanup() {
  # Best-effort destroy + teardown so the zone is left clean even on failure.
  if [ -f "$DIR/main.tf" ]; then
    (cd "$DIR" && TF_CLI_CONFIG_FILE="$DIR/tofurc" tofu destroy -auto-approve \
      -var "zone_id=$CF_ZONE_ID" >/dev/null 2>&1 || true)
  fi
  rm -rf "$DIR"
}
trap cleanup EXIT

ln -s "$REPO_ROOT/target/debug/terraform-provider-cloudflare" "$DIR/terraform-provider-cloudflare"

cat > "$DIR/tofurc" <<EOF
provider_installation {
  dev_overrides { "cramt/cloudflare" = "$DIR" }
  direct {}
}
EOF

cat > "$DIR/main.tf" <<EOF
terraform {
  required_providers {
    cloudflare = { source = "cramt/cloudflare" }
  }
}

provider "cloudflare" {}

variable "zone_id" { type = string }

# AAAA with a deliberately *un-normalized* (fully-expanded) IPv6 address. The
# server stores the compressed form; a naive provider perpetually diffs here.
resource "cloudflare_dns_record" "aaaa" {
  zone_id = var.zone_id
  name    = "tf-test-aaaa.${CF_ZONE_NAME}"
  type    = "AAAA"
  content = "2001:0db8:0000:0000:0000:0000:0000:0001"
  ttl     = 300
  tags    = ["env:test", "team:infra"]
}

# CNAME with mixed case + a trailing dot. The server lowercases and de-dots it.
resource "cloudflare_dns_record" "cname" {
  zone_id = var.zone_id
  name    = "tf-test-cname.${CF_ZONE_NAME}"
  type    = "CNAME"
  content = "Example.COM."
  ttl     = 300
}
EOF

export TF_CLI_CONFIG_FILE="$DIR/tofurc"
cd "$DIR"

echo "==> tofu init"
tofu init -input=false >/dev/null

echo "==> first apply (creates the records)"
tofu apply -input=false -auto-approve -var "zone_id=$CF_ZONE_ID"

echo "==> second plan — MUST be empty (exit code 0 from -detailed-exitcode)"
set +e
tofu plan -input=false -detailed-exitcode -var "zone_id=$CF_ZONE_ID"
code=$?
set -e

case "$code" in
  0) echo "✅ PASS: second plan is empty — no perpetual diff from server normalization" ;;
  2) echo "❌ FAIL: second plan shows changes — a normalized value is diffing (the bug)"; exit 1 ;;
  *) echo "❌ ERROR: tofu plan failed (exit $code)"; exit "$code" ;;
esac
