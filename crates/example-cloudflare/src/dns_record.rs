//! `cloudflare_dns_record` — the phase-1 resource, and the SDK's answer to the
//! perpetual-diff bugs in Cloudflare's OpenAPI-generated provider.
//!
//! The normalization story, field by field:
//!
//! - **`name`** is a quotient ([`RecordName`]): case- and trailing-dot-insensitive.
//!   It is **optional + computed** so the semantic-equality pre-pass (which keeps
//!   the prior, normalized bytes when the new value is canon-equal) doesn't collide
//!   with Terraform core's "planned must equal config" rule for plain attributes.
//! - **`content`** normalizes *type-dependently* (IPv6 compression for `AAAA`,
//!   case/trailing-dot for `CNAME`/`NS`, byte-exact otherwise), so it can't be a
//!   context-free quotient. It is optional + computed and suppressed in
//!   [`modify_plan`] via `keep_prior`.
//! - **`tags`** is a [`HashSet`] — order-insensitive by type, no dedup code.
//! - **`settings {}`** is a computed nested block: the server echoes settings you
//!   never set, and making every inner field `Computed` absorbs that instead of
//!   showing a spurious in-place update.

use std::collections::HashSet;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::sync::Arc;

use facet::Facet;
use terraform_provider::terraform;
use terraform_runtime::{
    async_trait, Computed, Ctx, Diag, Draft, PlanModifications, Resource, ResourceCtx,
    ResourceError, TfValue,
};

use crate::client::{res_err, ApiRecord, Cf, RecordWrite};

/// A DNS record name as a **quotient type**: two names that differ only by ASCII
/// case or a trailing dot are the same record, so we canonicalize at the parse
/// boundary and `==` on the representative is the equality. (Kills the CNAME-apex
/// perpetual diff — cloudflare/terraform-provider-cloudflare#2515.)
#[derive(Facet)]
#[facet(opaque, proxy = String)]
pub struct RecordName(String);

impl RecordName {
    fn canon(s: &str) -> String {
        s.trim_end_matches('.').to_ascii_lowercase()
    }
    pub fn new(s: impl Into<String>) -> Self {
        RecordName(Self::canon(&s.into()))
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[allow(clippy::infallible_try_from)]
impl TryFrom<String> for RecordName {
    type Error = std::convert::Infallible;
    fn try_from(s: String) -> Result<Self, Self::Error> {
        Ok(RecordName::new(s))
    }
}

#[allow(clippy::infallible_try_from)]
impl TryFrom<&RecordName> for String {
    type Error = std::convert::Infallible;
    fn try_from(n: &RecordName) -> Result<Self, Self::Error> {
        Ok(n.0.clone())
    }
}

#[derive(Facet)]
#[facet(terraform::resource("cloudflare_dns_record"))]
pub struct DnsRecordModel {
    /// The Cloudflare record ID and the resource's identity.
    #[facet(terraform::identity)]
    pub id: Computed<String>,

    /// The zone this record lives in. Moving a record between zones is a replace.
    #[facet(terraform::force_new)]
    pub zone_id: String,

    /// Record name. Optional + computed so normalization suppression is legal;
    /// presence is enforced in [`validate`](DnsRecordResource::validate).
    #[facet(terraform::optional)]
    pub name: Computed<Option<RecordName>>,

    /// Record type (`A`, `AAAA`, `CNAME`, `MX`, `TXT`, …). Updated in place — the
    /// API's `PUT` changes type without a destroy/create, sidestepping the
    /// replace-ordering "record already exists" bug (#750).
    #[facet(rename = "type")]
    pub r#type: String,

    /// The record value. Optional + computed; type-dependent normalization is
    /// suppressed in [`modify_plan`](DnsRecordResource::modify_plan).
    #[facet(terraform::optional)]
    pub content: Computed<Option<String>>,

    /// TTL in seconds; `1` means automatic. Optional + computed (the server forces
    /// `1` for proxied records).
    #[facet(terraform::optional)]
    pub ttl: Computed<Option<i64>>,

    /// Whether to proxy through Cloudflare (A/AAAA/CNAME only).
    pub proxied: Option<bool>,

    /// Priority (required for MX/SRV/URI; echoed back otherwise).
    #[facet(terraform::optional)]
    pub priority: Computed<Option<i64>>,

    /// Custom tags. A `HashSet` so order is irrelevant for free.
    pub tags: Option<HashSet<String>>,

    pub comment: Option<String>,

    /// Server-managed record settings. A computed nested block: Cloudflare echoes
    /// these even when unset, and computed absorbs that instead of a spurious
    /// in-place update (#5858).
    #[facet(terraform::block)]
    pub settings: Option<RecordSettings>,

    pub proxiable: Computed<Option<bool>>,
    pub created_on: Computed<Option<String>>,
    pub modified_on: Computed<Option<String>>,
}

#[derive(Facet, Clone, PartialEq)]
pub struct RecordSettings {
    pub flatten_cname: Computed<Option<bool>>,
    pub ipv4_only: Computed<Option<bool>>,
    pub ipv6_only: Computed<Option<bool>>,
}

/// Canonicalize `content` for a given record `type`. This is *context-dependent*
/// (it needs the sibling `type`), which is exactly why it lives here and rides
/// `modify_plan`, rather than being a context-free quotient like [`RecordName`].
fn canon_content(rtype: &str, content: &str) -> String {
    match rtype.to_ascii_uppercase().as_str() {
        // The server compresses IPv6; compare on the canonical form.
        "AAAA" => content
            .parse::<Ipv6Addr>()
            .map(|a| a.to_string())
            .unwrap_or_else(|_| content.to_string()),
        "A" => content
            .parse::<Ipv4Addr>()
            .map(|a| a.to_string())
            .unwrap_or_else(|_| content.to_string()),
        // Hostnames: case- and trailing-dot-insensitive.
        "CNAME" | "NS" | "PTR" => content.trim_end_matches('.').to_ascii_lowercase(),
        // TXT and everything else: byte-exact.
        _ => content.to_string(),
    }
}

/// A user-settable computed field, if it has a value.
fn set<T>(field: &Computed<Option<T>>) -> Option<&T> {
    field.known().and_then(Option::as_ref)
}

/// Build the API write body from the planned model.
fn to_write(m: &DnsRecordModel) -> RecordWrite {
    let mut tags: Vec<String> = m
        .tags
        .as_ref()
        .map(|s| s.iter().cloned().collect())
        .unwrap_or_default();
    tags.sort(); // deterministic wire output; Cloudflare treats tags unordered
    RecordWrite {
        r#type: m.r#type.clone(),
        name: set(&m.name)
            .map(|n| n.as_str().to_string())
            .unwrap_or_default(),
        content: set(&m.content).cloned(),
        ttl: set(&m.ttl).copied().unwrap_or(1),
        proxied: m.proxied,
        priority: set(&m.priority).copied(),
        comment: m.comment.clone(),
        tags,
    }
}

/// Project an API record onto the model (server state — the source of truth for
/// drift and computed fields).
fn from_api(zone_id: String, r: ApiRecord) -> DnsRecordModel {
    DnsRecordModel {
        id: r.id.into(),
        zone_id,
        name: Some(RecordName::new(r.name)).into(),
        r#type: r.r#type,
        content: r.content.into(),
        ttl: r.ttl.into(),
        proxied: r.proxied,
        priority: r.priority.into(),
        tags: if r.tags.is_empty() {
            None
        } else {
            Some(r.tags.into_iter().collect())
        },
        comment: r.comment,
        settings: Some(RecordSettings {
            flatten_cname: r.settings.flatten_cname.into(),
            ipv4_only: r.settings.ipv4_only.into(),
            ipv6_only: r.settings.ipv6_only.into(),
        }),
        proxiable: r.proxiable.into(),
        created_on: r.created_on.into(),
        modified_on: r.modified_on.into(),
    }
}

/// The `cloudflare_dns_record` handler.
pub struct DnsRecordResource {
    pub cf: Arc<Cf>,
}

#[async_trait]
impl Resource for DnsRecordResource {
    type Model = DnsRecordModel;

    async fn validate(_ctx: &mut Ctx, config: Draft<DnsRecordModel>) -> Vec<Diag> {
        let mut diags = Vec::new();
        if config.get::<String>("name") == TfValue::Null {
            diags.push(Diag::error("record name is required", "`name` must be set").at(["name"]));
        }
        // The remaining rules depend on the type.
        let TfValue::Known(rtype) = config.get::<String>("type") else {
            return diags;
        };
        let rtype = rtype.to_ascii_uppercase();
        if config.get("proxied") == TfValue::Known(true)
            && !matches!(rtype.as_str(), "A" | "AAAA" | "CNAME")
        {
            diags.push(
                Diag::error(
                    "proxied is only valid for A, AAAA and CNAME records",
                    format!("a {rtype} record cannot be proxied"),
                )
                .at(["proxied"]),
            );
        }
        if matches!(rtype.as_str(), "MX" | "SRV" | "URI")
            && config.get::<i64>("priority") == TfValue::Null
        {
            diags.push(
                Diag::error(
                    "priority is required for this record type",
                    format!("{rtype} records require `priority`"),
                )
                .at(["priority"]),
            );
        }
        diags
    }

    async fn create(
        &self,
        _ctx: &mut ResourceCtx<DnsRecordModel>,
        planned: DnsRecordModel,
    ) -> Result<DnsRecordModel, ResourceError> {
        let rec = self
            .cf
            .create_record(&planned.zone_id, &to_write(&planned))
            .await?;
        Ok(from_api(planned.zone_id, rec))
    }

    async fn read(
        &self,
        _ctx: &mut Ctx,
        current: DnsRecordModel,
    ) -> Result<Option<DnsRecordModel>, ResourceError> {
        match self
            .cf
            .get_record(&current.zone_id, current.id.get()?)
            .await?
        {
            Some(rec) => Ok(Some(from_api(current.zone_id, rec))),
            None => Ok(None),
        }
    }

    async fn update(
        &self,
        _ctx: &mut ResourceCtx<DnsRecordModel>,
        planned: DnsRecordModel,
        _prior: DnsRecordModel,
    ) -> Result<DnsRecordModel, ResourceError> {
        let rec = self
            .cf
            .update_record(&planned.zone_id, planned.id.get()?, &to_write(&planned))
            .await?;
        Ok(from_api(planned.zone_id, rec))
    }

    async fn delete(&self, _ctx: &mut Ctx, prior: DnsRecordModel) -> Result<(), ResourceError> {
        self.cf.delete_record(&prior.zone_id, prior.id.get()?).await
    }

    async fn import(&self, _ctx: &mut Ctx, id: String) -> Result<DnsRecordModel, ResourceError> {
        let (zone_id, record_id) = id.split_once('/').ok_or_else(|| {
            ResourceError::new("invalid import ID").with_detail("expected `<zone_id>/<record_id>`")
        })?;
        let rec = self
            .cf
            .get_record(zone_id, record_id)
            .await?
            .ok_or_else(|| res_err("import DNS record", "no record with that ID"))?;
        Ok(from_api(zone_id.to_string(), rec))
    }

    /// Suppress the type-dependent `content` normalization diff: if the proposed
    /// content canonicalizes to the same value as the prior state, keep the prior
    /// (server-normalized) bytes so the plan is a no-op.
    async fn modify_plan(
        &self,
        _ctx: &mut Ctx,
        prior: Option<DnsRecordModel>,
        proposed: Draft<DnsRecordModel>,
    ) -> Result<PlanModifications, ResourceError> {
        let mut mods = PlanModifications::new();
        if let (Some(prior), TfValue::Known(rtype), TfValue::Known(content)) = (
            prior,
            proposed.get::<String>("type"),
            proposed.get::<String>("content"),
        ) {
            let same =
                |old: &String| canon_content(&rtype, &content) == canon_content(&prior.r#type, old);
            if set(&prior.content).is_some_and(same) {
                mods = mods.keep_prior("content");
            }
        }
        Ok(mods)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_name_canonicalizes_case_and_trailing_dot() {
        assert_eq!(RecordName::new("Test.CRAMT.dk.").as_str(), "test.cramt.dk");
        // Equality is on the representative.
        let a = RecordName::new("WWW.cramt.dk");
        let b = RecordName::new("www.cramt.dk.");
        assert_eq!(
            <String>::try_from(&a).unwrap(),
            <String>::try_from(&b).unwrap()
        );
    }

    #[test]
    fn aaaa_content_compresses_like_the_server() {
        assert_eq!(
            canon_content("AAAA", "2001:0db8:0000:0000:0000:0000:0000:0001"),
            canon_content("AAAA", "2001:db8::1")
        );
    }

    #[test]
    fn cname_content_is_case_and_dot_insensitive() {
        assert_eq!(
            canon_content("CNAME", "Example.COM."),
            canon_content("CNAME", "example.com")
        );
    }

    #[test]
    fn txt_content_is_byte_exact() {
        assert_ne!(canon_content("TXT", "Hello"), canon_content("TXT", "hello"));
    }
}
