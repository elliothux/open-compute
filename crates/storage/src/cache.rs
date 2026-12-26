//! Response-cache metrics snapshot shape reported by runtime observability.

/// Point-in-time response-cache counters reported by operator stats endpoints.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CacheStats {
    /// Reachable cache entries.
    pub entries: u64,
    /// Logical immutable body bytes referenced by entries.
    pub body_bytes: u64,
    /// On-disk SQLite metadata bytes.
    pub metadata_bytes: u64,
    /// Live stale-refresh leases.
    pub active_refreshes: u64,
    /// Process-local database handles.
    pub open_databases: u64,
}
