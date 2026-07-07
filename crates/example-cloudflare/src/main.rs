//! A real-world Cloudflare provider built on `tofu-sdk-rs`.
//!
//! Phase 1 ships one resource — [`cloudflare_dns_record`](dns_record) — but it is
//! the resource that best exposes the failure mode of OpenAPI-generated providers:
//! Cloudflare *normalizes* record values server-side (IPv6 compression, hostname
//! case/trailing-dot, echoed `settings`), so a naive schema shows a perpetual
//! diff. This provider makes those diffs disappear using the SDK's type-driven
//! levers, each mapped to a real bug in Cloudflare's official provider:
//!
//! - `name` is a **quotient type** ([`RecordName`](dns_record::RecordName)) —
//!   context-free case/trailing-dot canonicalization, auto-harvested into the
//!   semantic-equality pre-pass. (kills the CNAME-apex perpetual diff, #2515)
//! - `content` normalization is **type-dependent** (IPv6 vs hostname vs byte-exact)
//!   so it can't be a context-free quotient; it rides `modify_plan`'s `keep_prior`.
//! - `tags` is a **`HashSet`** — order-insensitive for free (the `Vec` vs `HashSet`
//!   design law).
//! - `settings {}` is a **computed nested block** — the server echoes settings you
//!   never set, and the SDK's computed-in-block support absorbs that. (kills the
//!   always-updates-in-place bug, #5858)
//!
//! Auth is a scoped API token (Bearer), from the provider `api_token` or the
//! `CLOUDFLARE_API_TOKEN` environment variable. See the crate README for a
//! `dev_overrides` recipe.

mod client;
mod config;
mod dns_record;

use std::sync::Arc;

use terraform_runtime::{serve, Provider};

use client::Cf;
use config::CloudflareConfig;
use dns_record::DnsRecordResource;

#[tokio::main]
async fn main() {
    let provider = Provider::builder()
        .provider_config::<CloudflareConfig>()
        .configure(config::configure)
        .resource_with(|cf: Arc<Cf>| DnsRecordResource { cf })
        .build()
        .expect("provider definition is valid");

    if let Err(err) = serve(provider).await {
        eprintln!("terraform-provider-cloudflare: failed to serve: {err}");
        std::process::exit(1);
    }
}
