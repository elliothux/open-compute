//! Typed resource lifecycle and immutable version-binding repository.

use crate::control_db::ControlDb;
use open_compute_core::{
    BindingKind, ErrorCode, InstanceId, PlatformError, RequestId, ResourceAvailability, ResourceId,
    ResourceState,
};
use rusqlite::{OptionalExtension, Transaction, params};
use serde::Serialize;
use sha2::{Digest as _, Sha256};
use std::str::FromStr;

/// Derive the stable, domain-separated 32-hex Cloudflare v4 public resource ID for kinds that expose one.
#[must_use]
pub fn public_resource_id(
    instance_id: InstanceId,
    kind: BindingKind,
    resource_id: ResourceId,
) -> Option<String> {
    let scope = match kind {
        BindingKind::KvNamespace => "kv-namespace",
        BindingKind::D1Database => "d1-database",
        BindingKind::DoNamespace => "durable-object-namespace",
        _ => return None,
    };
    let mut hasher = Sha256::new();
    hasher.update(b"open-compute/cloudflare-v4/v1\0");
    hasher.update(scope.as_bytes());
    hasher.update([0]);
    hasher.update(instance_id.as_uuid().as_bytes());
    hasher.update([0]);
    hasher.update(resource_id.to_string().as_bytes());
    Some(hex::encode(hasher.finalize())[..32].to_owned())
}

pub(crate) fn is_valid_public_resource_id(public_id: &str) -> bool {
    public_id.len() == 32
        && public_id
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

pub(crate) fn backfill_public_ids(tx: &Transaction<'_>) -> Result<(), PlatformError> {
    let instance_id: Option<InstanceId> = tx
        .query_row(
            "SELECT instance_id FROM instance_identity LIMIT 1",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| db_error())?;
    let Some(instance_id) = instance_id else {
        return Ok(());
    };
    let rows = {
        let mut statement = tx
            .prepare(
                "SELECT id, kind FROM resources
                 WHERE public_id IS NULL
                   AND kind IN ('kv_namespace', 'd1_database', 'do_namespace')",
            )
            .map_err(|_| db_error())?;
        let mapped = statement
            .query_map([], |row| {
                Ok((row.get::<_, ResourceId>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|_| db_error())?;
        collect_rows(mapped)?
    };
    for (resource_id, kind_raw) in rows {
        let kind = BindingKind::from_str(&kind_raw).map_err(|_| resource_invariant())?;
        let Some(public_id) = public_resource_id(instance_id, kind, resource_id) else {
            return Err(resource_invariant());
        };
        tx.execute(
            "UPDATE resources SET public_id = ?1 WHERE id = ?2 AND public_id IS NULL",
            params![public_id, resource_id],
        )
        .map_err(|_| db_error())?;
    }
    Ok(())
}

/// Persisted resource authority row.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ResourceRecord {
    /// Immutable resource identity.
    pub id: ResourceId,
    /// Owning instance.
    pub instance_id: InstanceId,
    /// Static product kind.
    pub kind: BindingKind,
    /// Instance-and-kind-local display name.
    pub name: String,
    /// Durable lifecycle state.
    pub state: ResourceState,
    /// Independent persisted health state.
    pub availability: ResourceAvailability,
    /// Stable health reason when not healthy.
    pub availability_code: Option<String>,
    /// Binding-breaking specification generation.
    pub spec_generation: u64,
    /// Product driver schema version.
    pub driver_schema_version: u32,
    /// Creation timestamp.
    pub created_at_ms: i64,
    /// Last mutation timestamp.
    pub updated_at_ms: i64,
    /// Tombstone timestamp.
    pub deleted_at_ms: Option<i64>,
}

/// Registered reason a resource identity must remain reachable.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ResourceReferrer {
    /// Referenced resource.
    pub resource_id: ResourceId,
    /// Owning subsystem token.
    pub referrer_kind: String,
    /// Stable subsystem-local identity.
    pub referrer_id: String,
    /// Registration timestamp.
    pub created_at_ms: i64,
}

/// Create-idempotency reservation outcome.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ResourceCreateReservation {
    /// New creating row was inserted atomically with the idempotency row.
    Reserved(ResourceRecord),
    /// Same running operation must reconcile this existing resource identity.
    Continue(ResourceRecord),
    /// Same operation already completed; value is the exact response bytes.
    Complete(Vec<u8>),
}

/// Delete-idempotency reservation outcome.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ResourceDeleteReservation {
    /// New delete operation owns its durable reservation.
    Reserved(ResourceRecord),
    /// A prior interrupted delete must continue from persisted resource state.
    Continue(ResourceRecord),
    /// The operation already completed; value is the exact response bytes.
    Complete(Vec<u8>),
}

/// Input for an atomic resource-delete idempotency reservation.
#[derive(Clone, Debug)]
pub struct ReserveResourceDelete<'a> {
    /// Owning instance.
    pub instance_id: InstanceId,
    /// Resource selected by the instance-scoped route.
    pub resource_id: ResourceId,
    /// Required idempotency key.
    pub idempotency_key: &'a str,
    /// Master-key fingerprint identifier.
    pub fingerprint_key_id: &'a str,
    /// Secret-keyed canonical request fingerprint.
    pub request_fingerprint: &'a [u8; 32],
    /// Reservation timestamp.
    pub now_ms: i64,
    /// Idempotency expiry timestamp.
    pub expires_at_ms: i64,
}

/// Input for atomic resource-create reservation.
#[derive(Clone, Debug)]
pub struct ReserveResourceCreate<'a> {
    /// Owning instance.
    pub instance_id: InstanceId,
    /// Product kind.
    pub kind: BindingKind,
    /// Display name.
    pub name: &'a str,
    /// Required idempotency key.
    pub idempotency_key: &'a str,
    /// Master-key fingerprint used for request HMAC.
    pub fingerprint_key_id: &'a str,
    /// Secret-keyed canonical request fingerprint.
    pub request_fingerprint: &'a [u8; 32],
    /// Identity allocated for a first insertion.
    pub resource_id: ResourceId,
    /// Product driver schema version.
    pub driver_schema_version: u32,
    /// Audit request identity.
    pub request_id: RequestId,
    /// Transaction timestamp.
    pub now_ms: i64,
    /// Idempotency expiry timestamp.
    pub expires_at_ms: i64,
}

/// Resource and binding authority over `control.sqlite`.
#[derive(Clone, Copy, Debug)]
pub struct ResourceRepository<'a> {
    db: &'a ControlDb,
}

type ExistingCreate = (Vec<u8>, String, Option<Vec<u8>>, Option<String>);

mod repository;

pub(crate) fn read_resource_conn(
    conn: &rusqlite::Connection,
    instance_id: InstanceId,
    resource_id: ResourceId,
) -> Result<ResourceRecord, PlatformError> {
    conn.query_row(
        "SELECT id, (SELECT instance_id FROM instance_identity), kind, name, state, availability,
                availability_code, spec_generation, driver_schema_version,
                created_at_ms, updated_at_ms, deleted_at_ms
         FROM resources WHERE id = ?1 AND (SELECT instance_id FROM instance_identity) = ?2",
        params![resource_id, instance_id],
        map_resource,
    )
    .optional()
    .map_err(|_| db_error())?
    .ok_or_else(resource_not_found)
}

fn read_resource_tx(
    tx: &Transaction<'_>,
    instance_id: InstanceId,
    resource_id: ResourceId,
) -> Result<ResourceRecord, PlatformError> {
    read_resource_conn(tx, instance_id, resource_id)
}

fn has_referrers(tx: &Transaction<'_>, resource_id: ResourceId) -> Result<bool, PlatformError> {
    tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM resource_referrers WHERE resource_id = ?1)
             OR EXISTS(SELECT 1 FROM ai_search_r2_sources WHERE bucket_resource_id = ?1)",
        [resource_id],
        |row| row.get(0),
    )
    .map_err(|_| db_error())
}

fn map_ai_search_r2_referrer(row: &rusqlite::Row<'_>) -> rusqlite::Result<ResourceReferrer> {
    Ok(ResourceReferrer {
        resource_id: row.get(0)?,
        referrer_kind: "ai_search_r2_source".to_owned(),
        referrer_id: row.get(1)?,
        created_at_ms: row.get(2)?,
    })
}

fn map_resource(row: &rusqlite::Row<'_>) -> rusqlite::Result<ResourceRecord> {
    map_resource_offset(row, 0)
}

pub(crate) fn map_resource_offset(
    row: &rusqlite::Row<'_>,
    offset: usize,
) -> rusqlite::Result<ResourceRecord> {
    let kind: String = row.get(offset + 2)?;
    let state: String = row.get(offset + 4)?;
    let availability: String = row.get(offset + 5)?;
    let generation: i64 = row.get(offset + 7)?;
    let schema: i64 = row.get(offset + 8)?;
    Ok(ResourceRecord {
        id: row.get(offset)?,
        instance_id: row.get(offset + 1)?,
        kind: BindingKind::from_str(&kind).map_err(|_| rusqlite::Error::InvalidQuery)?,
        name: row.get(offset + 3)?,
        state: ResourceState::from_str(&state).map_err(|_| rusqlite::Error::InvalidQuery)?,
        availability: ResourceAvailability::from_str(&availability)
            .map_err(|_| rusqlite::Error::InvalidQuery)?,
        availability_code: row.get(offset + 6)?,
        spec_generation: u64::try_from(generation).map_err(|_| rusqlite::Error::InvalidQuery)?,
        driver_schema_version: u32::try_from(schema).map_err(|_| rusqlite::Error::InvalidQuery)?,
        created_at_ms: row.get(offset + 9)?,
        updated_at_ms: row.get(offset + 10)?,
        deleted_at_ms: row.get(offset + 11)?,
    })
}

fn map_referrer(row: &rusqlite::Row<'_>) -> rusqlite::Result<ResourceReferrer> {
    Ok(ResourceReferrer {
        resource_id: row.get(0)?,
        referrer_kind: row.get(1)?,
        referrer_id: row.get(2)?,
        created_at_ms: row.get(3)?,
    })
}

fn collect_rows<T>(
    rows: rusqlite::MappedRows<'_, impl FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<T>>,
) -> Result<Vec<T>, PlatformError> {
    let mut output = Vec::new();
    for row in rows {
        output.push(row.map_err(|_| resource_invariant())?);
    }
    Ok(output)
}

fn require_instance(tx: &Transaction<'_>, instance_id: InstanceId) -> Result<(), PlatformError> {
    let exists: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM instance_identity WHERE instance_id = ?1)",
            [instance_id],
            |row| row.get(0),
        )
        .map_err(|_| db_error())?;
    if !exists {
        return Err(resource_not_found());
    }
    Ok(())
}

fn validate_name(name: &str) -> Result<(), PlatformError> {
    if name.is_empty()
        || name.chars().count() > 128
        || name.bytes().any(|byte| byte.is_ascii_control())
    {
        return Err(resource_invariant());
    }
    Ok(())
}

fn validate_idempotency_key(key: &str) -> Result<(), PlatformError> {
    if key.is_empty()
        || key.len() > 128
        || key
            .bytes()
            .any(|byte| byte.is_ascii_control() || byte == b' ')
    {
        return Err(PlatformError::new(
            ErrorCode::IdempotencyConflict,
            "idempotency key is invalid",
        ));
    }
    Ok(())
}

fn audit(
    tx: &Transaction<'_>,
    action: &str,
    target_type: &str,
    target_id: &str,
    request_id: RequestId,
    details: &[u8],
    now_ms: i64,
) -> Result<(), PlatformError> {
    tx.execute(
        "INSERT INTO control_audit_events
         (action, target_type, target_id, request_id, details_json, created_at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![action, target_type, target_id, request_id, details, now_ms,],
    )
    .map_err(|_| db_error())?;
    Ok(())
}

fn resource_not_found() -> PlatformError {
    PlatformError::new(ErrorCode::ResourceNotFound, "resource was not found")
}

fn resource_not_ready() -> PlatformError {
    PlatformError::new(
        ErrorCode::ResourceNotReady,
        "resource lifecycle does not admit this operation",
    )
}

fn resource_invariant() -> PlatformError {
    PlatformError::new(
        ErrorCode::ResourceInvariantViolation,
        "persisted resource invariant failed",
    )
}

fn db_error() -> PlatformError {
    PlatformError::new(ErrorCode::Internal, "control database operation failed")
}

#[cfg(test)]
#[path = "resources_tests.rs"]
mod tests;
