//! Provider configuration and the shared HTTP client (`Cf`, the *meta*).
//!
//! The only setting is a scoped API token, resolved from the provider block, else
//! the `CLOUDFLARE_API_TOKEN` environment variable. [`configure`] builds the
//! client and verifies the token once (`GET /user/tokens/verify`) so bad or
//! unscoped credentials fail fast with a clear diagnostic instead of surfacing on
//! the first resource.

use std::sync::Arc;

use facet::Facet;
use terraform_provider::terraform;
use terraform_runtime::Diag;

use crate::client::Cf;

/// Provider-level configuration.
#[derive(Facet, Default)]
pub struct CloudflareConfig {
    /// A scoped API token (create one with the "Edit zone DNS" template). Falls
    /// back to `CLOUDFLARE_API_TOKEN`. Sensitive: redacted in logs, never echoed
    /// back into state.
    #[facet(terraform::sensitive)]
    pub api_token: Option<String>,
}

/// Build the Cloudflare client from provider config, verifying the token once.
/// Returns a [`Diag`] (surfaced by Terraform as a provider-config error) if the
/// token is missing or invalid.
pub async fn configure(cfg: CloudflareConfig) -> Result<Arc<Cf>, Diag> {
    let token = cfg
        .api_token
        .or_else(|| std::env::var("CLOUDFLARE_API_TOKEN").ok())
        .filter(|t| !t.trim().is_empty())
        .ok_or_else(|| {
            Diag::error(
                "missing Cloudflare API token",
                "set the provider `api_token` or the CLOUDFLARE_API_TOKEN \
                 environment variable to a scoped token (Edit zone DNS)",
            )
            .at(["api_token"])
        })?;

    let cf = Cf::new(token);
    cf.verify_token()
        .await
        .map_err(|e| Diag::error("cannot authenticate to Cloudflare", e))?;

    Ok(Arc::new(cf))
}
