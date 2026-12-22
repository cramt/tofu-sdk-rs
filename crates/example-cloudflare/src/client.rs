//! The Cloudflare API client (the provider *meta*) and its wire types.
//!
//! Requests are small Facet DTOs we fully control ([`RecordWrite`], serialized by
//! `facet-json`). Responses are read through the dynamic [`facet_value::Value`]
//! rather than a typed struct — Cloudflare returns many fields we don't model
//! (`meta`, `*_modified_on`, `zone_name`, …), and a dynamic read tolerates those
//! extras and any future additions. This is the same foreign-JSON idiom
//! `example-nix` uses, and it keeps us off serde per the workspace's no-serde law.

use facet::Facet;
use facet_value::Value as JsonValue;
use reqwest::Method;
use terraform_runtime::ResourceError;

const API_BASE: &str = "https://api.cloudflare.com/client/v4";

/// The configured provider state handed to every handler: an authenticated HTTP
/// client for the Cloudflare v4 API.
pub struct Cf {
    http: reqwest::Client,
    token: String,
}

/// A DNS record as returned by the API — only the fields this provider consumes.
#[derive(Debug, Clone)]
pub struct ApiRecord {
    pub id: String,
    pub name: String,
    pub r#type: String,
    pub content: Option<String>,
    pub ttl: Option<i64>,
    pub proxied: Option<bool>,
    pub priority: Option<i64>,
    pub comment: Option<String>,
    pub tags: Vec<String>,
    pub proxiable: Option<bool>,
    pub created_on: Option<String>,
    pub modified_on: Option<String>,
    pub settings: ApiSettings,
}

/// The server-echoed `settings` sub-object.
#[derive(Debug, Clone, Default)]
pub struct ApiSettings {
    pub flatten_cname: Option<bool>,
    pub ipv4_only: Option<bool>,
    pub ipv6_only: Option<bool>,
}

/// The create/update request body. We own every key, so a Facet DTO is clean
/// here; `#[facet(rename = "type")]` maps the keyword field to the API's `type`.
/// `settings` is intentionally not written in phase 1 (it is read back as a
/// computed block); a null-omitting write path is a follow-up.
#[derive(Facet)]
pub struct RecordWrite {
    #[facet(rename = "type")]
    pub r#type: String,
    pub name: String,
    pub content: Option<String>,
    pub ttl: i64,
    pub proxied: Option<bool>,
    pub priority: Option<i64>,
    pub comment: Option<String>,
    pub tags: Vec<String>,
}

impl Cf {
    pub fn new(token: String) -> Self {
        Self {
            http: reqwest::Client::new(),
            token,
        }
    }

    /// `GET /user/tokens/verify` — fail fast on a missing/unscoped token.
    pub async fn verify_token(&self) -> Result<(), String> {
        self.send(Method::GET, format!("{API_BASE}/user/tokens/verify"), None)
            .await?;
        Ok(())
    }

    pub async fn create_record(
        &self,
        zone: &str,
        body: &RecordWrite,
    ) -> Result<ApiRecord, ResourceError> {
        let json = facet_json::to_string(body).map_err(|e| res_err("encode create body", e))?;
        let envelope = self
            .send(
                Method::POST,
                format!("{API_BASE}/zones/{zone}/dns_records"),
                Some(json),
            )
            .await
            .map_err(|e| res_err("create DNS record", e))?;
        parse_result(&envelope)
    }

    /// Read a record; `Ok(None)` when it no longer exists (HTTP 404) so the
    /// runtime plans a recreate (drift detection).
    pub async fn get_record(
        &self,
        zone: &str,
        id: &str,
    ) -> Result<Option<ApiRecord>, ResourceError> {
        let url = format!("{API_BASE}/zones/{zone}/dns_records/{id}");
        let resp = self
            .http
            .get(&url)
            .bearer_auth(&self.token)
            .send()
            .await
            .map_err(|e| res_err("read DNS record", e))?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let text = resp
            .text()
            .await
            .map_err(|e| res_err("read DNS record", e))?;
        let json: JsonValue = facet_json::from_str(&text)
            .map_err(|e| res_err("read DNS record: invalid JSON from Cloudflare", e))?;
        if !is_success(&json) {
            return Err(res_err("read DNS record", cf_errors(&json)));
        }
        Ok(Some(parse_result(&json)?))
    }

    pub async fn update_record(
        &self,
        zone: &str,
        id: &str,
        body: &RecordWrite,
    ) -> Result<ApiRecord, ResourceError> {
        let json = facet_json::to_string(body).map_err(|e| res_err("encode update body", e))?;
        let envelope = self
            .send(
                Method::PUT,
                format!("{API_BASE}/zones/{zone}/dns_records/{id}"),
                Some(json),
            )
            .await
            .map_err(|e| res_err("update DNS record", e))?;
        parse_result(&envelope)
    }

    pub async fn delete_record(&self, zone: &str, id: &str) -> Result<(), ResourceError> {
        self.send(
            Method::DELETE,
            format!("{API_BASE}/zones/{zone}/dns_records/{id}"),
            None,
        )
        .await
        .map_err(|e| res_err("delete DNS record", e))?;
        Ok(())
    }

    /// Send a request and return the parsed envelope, mapping a non-2xx / API
    /// `success: false` into a joined error string. 404 is *not* special-cased
    /// here — [`get_record`](Cf::get_record) handles that itself.
    async fn send(
        &self,
        method: Method,
        url: String,
        body: Option<String>,
    ) -> Result<JsonValue, String> {
        let mut req = self.http.request(method, &url).bearer_auth(&self.token);
        if let Some(b) = body {
            req = req.header("content-type", "application/json").body(b);
        }
        let resp = req.send().await.map_err(|e| e.to_string())?;
        let text = resp.text().await.map_err(|e| e.to_string())?;
        let json: JsonValue = facet_json::from_str(&text)
            .map_err(|e| format!("invalid JSON from Cloudflare: {e}; body: {text}"))?;
        if !is_success(&json) {
            return Err(cf_errors(&json));
        }
        Ok(json)
    }
}

// --- dynamic-Value helpers -------------------------------------------------

fn is_success(envelope: &JsonValue) -> bool {
    obj_bool(envelope, "success").unwrap_or(false)
}

fn cf_errors(envelope: &JsonValue) -> String {
    let Some(arr) = envelope
        .as_object()
        .and_then(|o| o.get("errors"))
        .and_then(|v| v.as_array())
    else {
        return "Cloudflare API returned success=false with no error detail".to_string();
    };
    let msgs: Vec<String> = (0..arr.len())
        .filter_map(|i| arr.get(i))
        .map(|e| {
            let message = obj_str(e, "message").unwrap_or_default();
            match obj_i64(e, "code") {
                Some(code) => format!("[{code}] {message}"),
                None => message,
            }
        })
        .collect();
    if msgs.is_empty() {
        "Cloudflare API returned success=false".to_string()
    } else {
        msgs.join("; ")
    }
}

fn parse_result(envelope: &JsonValue) -> Result<ApiRecord, ResourceError> {
    let result = envelope
        .as_object()
        .and_then(|o| o.get("result"))
        .ok_or_else(|| ResourceError::new("Cloudflare response missing `result`"))?;
    parse_record(result)
}

fn parse_record(v: &JsonValue) -> Result<ApiRecord, ResourceError> {
    let id = obj_str(v, "id").ok_or_else(|| ResourceError::new("DNS record missing `id`"))?;
    let name = obj_str(v, "name").ok_or_else(|| ResourceError::new("DNS record missing `name`"))?;
    let r#type =
        obj_str(v, "type").ok_or_else(|| ResourceError::new("DNS record missing `type`"))?;
    let settings = v.as_object().and_then(|o| o.get("settings"));
    Ok(ApiRecord {
        id,
        name,
        r#type,
        content: obj_str(v, "content"),
        ttl: obj_i64(v, "ttl"),
        proxied: obj_bool(v, "proxied"),
        priority: obj_i64(v, "priority"),
        comment: obj_str(v, "comment"),
        tags: obj_str_vec(v, "tags"),
        proxiable: obj_bool(v, "proxiable"),
        created_on: obj_str(v, "created_on"),
        modified_on: obj_str(v, "modified_on"),
        settings: ApiSettings {
            flatten_cname: settings.and_then(|s| obj_bool(s, "flatten_cname")),
            ipv4_only: settings.and_then(|s| obj_bool(s, "ipv4_only")),
            ipv6_only: settings.and_then(|s| obj_bool(s, "ipv6_only")),
        },
    })
}

fn obj_str(v: &JsonValue, key: &str) -> Option<String> {
    Some(v.as_object()?.get(key)?.as_string()?.as_str().to_string())
}

fn obj_bool(v: &JsonValue, key: &str) -> Option<bool> {
    v.as_object()?.get(key)?.as_bool()
}

fn obj_i64(v: &JsonValue, key: &str) -> Option<i64> {
    v.as_object()?.get(key)?.as_number()?.to_i64()
}

fn obj_str_vec(v: &JsonValue, key: &str) -> Vec<String> {
    let Some(arr) = v
        .as_object()
        .and_then(|o| o.get(key))
        .and_then(|x| x.as_array())
    else {
        return Vec::new();
    };
    (0..arr.len())
        .filter_map(|i| Some(arr.get(i)?.as_string()?.as_str().to_string()))
        .collect()
}

/// Build a [`ResourceError`] from a context label + an underlying error.
pub fn res_err(context: &str, err: impl std::fmt::Display) -> ResourceError {
    ResourceError::new(context.to_string()).with_detail(err.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    // A realistic Cloudflare response, including fields we deliberately do NOT
    // model (`meta`, `zone_name`, `comment_modified_on`, `tags_modified_on`) — the
    // dynamic read must ignore them, not error.
    const SAMPLE: &str = r#"{
      "success": true, "errors": [], "messages": [],
      "result": {
        "id": "abc123", "zone_id": "z1", "zone_name": "cramt.dk",
        "name": "test.cramt.dk", "type": "AAAA", "content": "2001:db8::1",
        "proxiable": true, "proxied": false, "ttl": 1,
        "settings": { "ipv4_only": false, "ipv6_only": false },
        "meta": { "auto_added": false }, "comment": null, "tags": ["team:infra"],
        "comment_modified_on": null, "tags_modified_on": "2024-01-01T00:00:00Z",
        "created_on": "2024-01-01T00:00:00Z", "modified_on": "2024-01-01T00:00:00Z"
      }
    }"#;

    #[test]
    fn parses_record_and_ignores_unmodeled_fields() {
        let json: JsonValue = facet_json::from_str(SAMPLE).expect("valid JSON");
        let rec = parse_result(&json).expect("parses");
        assert_eq!(rec.id, "abc123");
        assert_eq!(rec.r#type, "AAAA");
        assert_eq!(rec.content.as_deref(), Some("2001:db8::1"));
        assert_eq!(rec.ttl, Some(1));
        assert_eq!(rec.proxied, Some(false));
        assert_eq!(rec.proxiable, Some(true));
        assert_eq!(rec.tags, vec!["team:infra".to_string()]);
        assert_eq!(rec.settings.ipv6_only, Some(false));
        assert_eq!(rec.comment, None); // JSON null -> None
    }

    #[test]
    fn extracts_error_detail() {
        let json: JsonValue = facet_json::from_str(
            r#"{"success":false,"errors":[{"code":81044,"message":"record not found"}],"result":null}"#,
        )
        .expect("valid JSON");
        assert!(!is_success(&json));
        assert_eq!(cf_errors(&json), "[81044] record not found");
    }

    // Pin exactly what we send on the wire, so facet-json's Option handling is a
    // known quantity rather than a live-API surprise.
    #[test]
    fn record_write_serialization_shape() {
        let body = RecordWrite {
            r#type: "AAAA".into(),
            name: "test.cramt.dk".into(),
            content: Some("2001:db8::1".into()),
            ttl: 1,
            proxied: Some(false),
            priority: None,
            comment: None,
            tags: vec!["team:infra".into()],
        };
        let json = facet_json::to_string(&body).expect("serializes");
        // The keyword field must land as `type`, not `r#type`.
        assert!(json.contains("\"type\""), "got: {json}");
        assert!(!json.contains("r#type"), "got: {json}");
        assert!(json.contains("2001:db8::1"), "got: {json}");
    }
}
