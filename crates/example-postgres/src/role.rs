//! `pg_role` — a PostgreSQL role (a "user" when it can log in).
//!
//! Demonstrates: a write-only secret (`password`), optional boolean flags with
//! handler-side defaults, in-place `ALTER` updates, existence drift detection via
//! `pg_roles`, import by name, and config validation. Also defines the plural
//! **`pg_roles` data source** (a dedicated, password-free model) to show a list
//! lookup.

use std::sync::Arc;

use deadpool_postgres::Object;
use facet::Facet;
use terraform_provider::terraform;
use terraform_runtime::{
    async_trait, Computed, Ctx, DataSourceError, DataSourceList, Diag, Draft, Resource,
    ResourceCtx, ResourceError, TfValue,
};

use crate::config::Pg;
use crate::sql::{ds_err, quote_ident, quote_literal, res_err};

/// A role / login user. `name` is the primary key and forces replacement on
/// rename. The boolean flags are plain optionals the handler defaults (omitting
/// one keeps it null in state, so it never drifts against the catalog).
/// `password` is write-only — it reaches the handler at apply time but is never
/// persisted to state.
#[derive(Facet)]
#[facet(terraform::resource("pg_role"))]
pub struct RoleModel {
    /// Role name. Renaming replaces the role.
    #[facet(terraform::force_new)]
    pub name: String,

    /// Whether the role may log in (i.e. is a "user"). Optional; treated as
    /// `true` when omitted. Left as configured (not drift-refreshed), so an
    /// omitted value stays null and never produces a perpetual diff.
    pub login: Option<bool>,

    /// Whether the role is a superuser. Optional; treated as `false` when omitted.
    pub superuser: Option<bool>,

    /// Whether the role may create databases. Optional; `false` when omitted.
    pub create_db: Option<bool>,

    /// Whether the role may create other roles. Optional; `false` when omitted.
    pub create_role: Option<bool>,

    /// The role's password. Write-only: used by `create`/`update` but nulled out
    /// of every persisted state.
    #[facet(terraform::write_only)]
    pub password: Option<String>,

    /// The role's catalog OID. Computed.
    pub oid: Computed<i64>,
}

/// Render the `WITH …` attribute clause shared by `CREATE`/`ALTER ROLE`.
/// `password` is interpolated as a quoted literal because DDL cannot bind it.
fn role_options(model: &RoleModel) -> String {
    // Optional flags take their documented defaults when omitted.
    let mut opts = vec![
        if model.login.unwrap_or(true) {
            "LOGIN"
        } else {
            "NOLOGIN"
        }
        .to_string(),
        if model.superuser.unwrap_or(false) {
            "SUPERUSER"
        } else {
            "NOSUPERUSER"
        }
        .to_string(),
        if model.create_db.unwrap_or(false) {
            "CREATEDB"
        } else {
            "NOCREATEDB"
        }
        .to_string(),
        if model.create_role.unwrap_or(false) {
            "CREATEROLE"
        } else {
            "NOCREATEROLE"
        }
        .to_string(),
    ];
    if let Some(password) = model.password.as_deref().filter(|p| !p.is_empty()) {
        opts.push(format!("PASSWORD {}", quote_literal(password)));
    }
    opts.join(" ")
}

/// Fetch a role's catalog OID by name, erroring if it has vanished.
async fn fetch_oid(db: &Object, name: &str) -> Result<i64, ResourceError> {
    let row = db
        .query_opt(
            "SELECT oid::int8 FROM pg_roles WHERE rolname = $1",
            &[&name],
        )
        .await
        .map_err(|e| res_err("failed to read role oid", e))?
        .ok_or_else(|| {
            res_err(
                "role disappeared",
                format!("role {name:?} not found after write"),
            )
        })?;
    Ok(row.get(0))
}

/// The `pg_role` handler.
pub struct RoleResource {
    pub pg: Arc<Pg>,
}

#[async_trait]
impl Resource for RoleResource {
    type Model = RoleModel;

    async fn validate(_ctx: &mut Ctx, config: Draft<RoleModel>) -> Vec<Diag> {
        let TfValue::Known(name) = config.get::<String>("name") else {
            return Vec::new();
        };
        if name.trim().is_empty() {
            return vec![Diag::error("invalid role name", "name must not be empty").at(["name"])];
        }
        if name.starts_with("pg_") {
            return vec![Diag::error(
                "reserved role name",
                "role names beginning with `pg_` are reserved by PostgreSQL",
            )
            .at(["name"])];
        }
        Vec::new()
    }

    async fn create(
        &self,
        ctx: &mut ResourceCtx<RoleModel>,
        mut planned: RoleModel,
    ) -> Result<RoleModel, ResourceError> {
        let db = self.pg.get().await.map_err(|e| res_err("connect", e))?;
        db.batch_execute(&format!(
            "CREATE ROLE {} WITH {}",
            quote_ident(&planned.name),
            role_options(&planned)
        ))
        .await
        .map_err(|e| res_err("failed to create role", e))?;
        // It exists now, even if reading it back fails.
        ctx.checkpoint(&planned);
        planned.oid = fetch_oid(&db, &planned.name).await?.into();
        Ok(planned)
    }

    async fn update(
        &self,
        _ctx: &mut ResourceCtx<RoleModel>,
        mut planned: RoleModel,
        _prior: RoleModel,
    ) -> Result<RoleModel, ResourceError> {
        let db = self.pg.get().await.map_err(|e| res_err("connect", e))?;
        db.batch_execute(&format!(
            "ALTER ROLE {} WITH {}",
            quote_ident(&planned.name),
            role_options(&planned)
        ))
        .await
        .map_err(|e| res_err("failed to alter role", e))?;
        planned.oid = fetch_oid(&db, &planned.name).await?.into();
        Ok(planned)
    }

    async fn read(
        &self,
        _ctx: &mut Ctx,
        mut current: RoleModel,
    ) -> Result<Option<RoleModel>, ResourceError> {
        let db = self.pg.get().await.map_err(|e| res_err("connect", e))?;
        let row = db
            .query_opt(
                "SELECT oid::int8 FROM pg_roles WHERE rolname = $1",
                &[&current.name],
            )
            .await
            .map_err(|e| res_err("failed to read role", e))?;
        let Some(row) = row else { return Ok(None) };
        // Only the computed `oid` is refreshed; the configured flags are left as
        // stored so an omitted (null) flag does not drift to its catalog value.
        current.oid = Computed::Known(row.get(0));
        Ok(Some(current))
    }

    async fn delete(&self, _ctx: &mut Ctx, prior: RoleModel) -> Result<(), ResourceError> {
        let db = self.pg.get().await.map_err(|e| res_err("connect", e))?;
        db.batch_execute(&format!("DROP ROLE IF EXISTS {}", quote_ident(&prior.name)))
            .await
            .map_err(|e| res_err("failed to drop role", e))?;
        Ok(())
    }

    async fn import(&self, _ctx: &mut Ctx, id: String) -> Result<RoleModel, ResourceError> {
        let db = self.pg.get().await.map_err(|e| res_err("connect", e))?;
        let row = db
            .query_opt(
                "SELECT oid::int8, rolcanlogin, rolsuper, rolcreatedb, rolcreaterole \
                 FROM pg_roles WHERE rolname = $1",
                &[&id],
            )
            .await
            .map_err(|e| res_err("failed to import role", e))?
            .ok_or_else(|| res_err("role not found", format!("no role named {id:?}")))?;
        Ok(RoleModel {
            name: id,
            login: Some(row.get(1)),
            superuser: Some(row.get(2)),
            create_db: Some(row.get(3)),
            create_role: Some(row.get(4)),
            password: None,
            oid: Computed::Known(row.get(0)),
        })
    }
}

// --- pg_roles: a plural list data source -----------------------------------
//
// A dedicated, secret-free model (so the lookup never surfaces a `password`
// field). The matches are published as a computed `results = list(object(...))`.

/// Filters for `pg_roles`.
#[derive(Facet)]
pub struct RoleFilter {
    /// Exact-match filter on role name. Omit to list every role.
    pub name: Option<String>,
}

/// One element of the `pg_roles` list.
#[derive(Facet)]
#[facet(terraform::data_source("pg_role"))]
pub struct RoleSummary {
    /// Role name.
    pub name: String,

    /// The role's catalog OID. Computed.
    pub oid: Computed<i64>,

    /// Whether the role can log in. Computed.
    pub can_login: Computed<bool>,

    /// Whether the role is a superuser. Computed.
    pub superuser: Computed<bool>,
}

/// The `pg_roles` list handler.
pub struct RolesDataSource {
    pub pg: Arc<Pg>,
}

#[async_trait]
impl DataSourceList for RolesDataSource {
    type Query = RoleFilter;
    type Model = RoleSummary;

    async fn list(
        &self,
        _ctx: &mut Ctx,
        query: RoleFilter,
    ) -> Result<Vec<RoleSummary>, DataSourceError> {
        let db = self.pg.get().await.map_err(|e| ds_err("connect", e))?;
        let rows = db
            .query(
                "SELECT rolname, oid::int8, rolcanlogin, rolsuper FROM pg_roles \
                 WHERE $1::text IS NULL OR rolname = $1 ORDER BY rolname",
                &[&query.name],
            )
            .await
            .map_err(|e| ds_err("failed to list roles", e))?;

        Ok(rows
            .into_iter()
            .map(|row| RoleSummary {
                name: row.get(0),
                oid: Computed::Known(row.get(1)),
                can_login: Computed::Known(row.get(2)),
                superuser: Computed::Known(row.get(3)),
            })
            .collect())
    }
}
