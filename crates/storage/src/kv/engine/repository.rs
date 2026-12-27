use super::*;

impl KvEngine {
    /// Initialize a new closed database in a private staging directory.
    pub fn create(
        path: &Path,
        instance_id: InstanceId,
        resource_id: ResourceId,
        created_at_ms: i64,
        quota_bytes: u64,
    ) -> Result<Self, PlatformError> {
        if quota_bytes < 256 * 1024 * 1024 || created_at_ms < 0 {
            return Err(invariant());
        }
        let parent = path.parent().ok_or_else(invariant)?;
        fs::validate_owned_dir(parent)?;
        fs::ensure_file_secure(path)?;
        let mut conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(map_sql)?;
        conn.execute_batch(
            "PRAGMA journal_mode = DELETE;
             PRAGMA synchronous = FULL;
             PRAGMA foreign_keys = ON;
             PRAGMA trusted_schema = OFF;",
        )
        .map_err(map_sql)?;
        crate::schema_migrations::migrate(&mut conn, crate::schema_migrations::DatabaseKind::Kv)
            .map_err(|_| corrupt())?;
        ensure_within_quota(&conn, quota_bytes)?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql)?;
        for (key, value) in [
            ("format", FORMAT.to_vec()),
            ("resource_id", resource_id.to_string().into_bytes()),
            ("instance_id", instance_id.to_string().into_bytes()),
            ("created_at_ms", created_at_ms.to_string().into_bytes()),
        ] {
            tx.execute(
                "INSERT INTO kv_meta(key, value) VALUES (?1, ?2)",
                params![key, value],
            )
            .map_err(map_sql)?;
        }
        tx.commit().map_err(map_sql)?;
        apply_quota(&conn, quota_bytes)?;
        quick_check_conn(&conn)?;
        conn.execute_batch("PRAGMA optimize;").map_err(map_sql)?;
        drop(conn);
        fs::chmod(path, DATABASE_FILE_MODE)?;
        fs::validate_owned_file(path)?;
        let file = fs::open_file(path, false, true)?;
        fs::validate_authority_fd(&file)?;
        file.sync_all().map_err(|_| storage_unavailable())?;
        drop(file);
        fs::fsync_dir(parent)?;
        Ok(Self {
            path: path.to_path_buf(),
            instance_id,
            resource_id,
            quota_bytes,
            owner: Arc::new(connections::ConnectionOwner {
                path: path.to_path_buf(),
                pool: Arc::new(KvConnectionPool::new(2)),
            }),
        })
    }

    /// Build an engine from a verified live product catalog row.
    pub fn from_record(
        path: PathBuf,
        record: &KvNamespaceRecord,
        connections: Arc<KvConnectionPool>,
    ) -> Result<Self, PlatformError> {
        if record.schema_version != KV_SCHEMA_VERSION
            || record.resource.driver_schema_version != KV_SCHEMA_VERSION
        {
            return Err(invariant());
        }
        let engine = Self {
            path: path.clone(),
            instance_id: record.resource.instance_id,
            resource_id: record.resource.id,
            quota_bytes: record.quota_bytes,
            owner: Arc::new(connections::ConnectionOwner {
                path,
                pool: connections,
            }),
        };
        engine.verify()?;
        Ok(engine)
    }

    /// Copy a verified closed backup into a new namespace identity.
    pub fn restore(
        source: &Path,
        destination: &Path,
        source_instance: InstanceId,
        source_resource: ResourceId,
        new_instance: InstanceId,
        new_resource: ResourceId,
        backup_id: &str,
        created_at_ms: i64,
        quota_bytes: u64,
    ) -> Result<Self, PlatformError> {
        fs::validate_owned_file(source)?;
        let mut source_conn = Connection::open_with_flags(
            source,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(map_sql)?;
        crate::schema_migrations::inspect(
            &mut source_conn,
            crate::schema_migrations::DatabaseKind::Kv,
        )
        .map_err(|_| corrupt())?;
        verify_identity(&source_conn, source_instance, source_resource)?;
        verify_schema(&source_conn)?;
        quick_check_conn(&source_conn)?;
        drop(source_conn);
        let parent = destination.parent().ok_or_else(invariant)?;
        fs::validate_owned_dir(parent)?;
        if destination.exists() || std::fs::symlink_metadata(destination).is_ok() {
            return Err(invariant());
        }
        let mut input = fs::open_file(source, false, false)?;
        let mut output = open_compute_host::open_regular_nofollow(destination, true, true, true)
            .map_err(|_| storage_unavailable())?;
        std::io::copy(&mut input, &mut output).map_err(|_| storage_unavailable())?;
        output.sync_all().map_err(|_| storage_unavailable())?;
        drop(output);
        fs::chmod(destination, DATABASE_FILE_MODE)?;
        let mut conn = Connection::open_with_flags(
            destination,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(map_sql)?;
        ensure_within_quota(&conn, quota_bytes)?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql)?;
        if uuid::Uuid::parse_str(backup_id)
            .ok()
            .is_none_or(|id| id.hyphenated().to_string() != backup_id)
        {
            return Err(invariant());
        }
        for (key, value) in [
            ("instance_id", new_instance.to_string().into_bytes()),
            ("resource_id", new_resource.to_string().into_bytes()),
            ("created_at_ms", created_at_ms.to_string().into_bytes()),
        ] {
            if tx
                .execute(
                    "UPDATE kv_meta SET value = ?1 WHERE key = ?2",
                    params![value, key],
                )
                .map_err(map_sql)?
                != 1
            {
                return Err(corrupt());
            }
        }
        tx.execute(
            "INSERT INTO kv_meta(key, value) VALUES ('restore_backup_id', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            [backup_id.as_bytes()],
        )
        .map_err(map_sql)?;
        tx.commit().map_err(map_sql)?;
        apply_quota(&conn, quota_bytes)?;
        verify_identity(&conn, new_instance, new_resource)?;
        quick_check_conn(&conn)?;
        drop(conn);
        let file = fs::open_file(destination, false, true)?;
        file.sync_all().map_err(|_| storage_unavailable())?;
        fs::fsync_dir(parent)?;
        Ok(Self {
            path: destination.to_path_buf(),
            instance_id: new_instance,
            resource_id: new_resource,
            quota_bytes,
            owner: Arc::new(connections::ConnectionOwner {
                path: destination.to_path_buf(),
                pool: Arc::new(KvConnectionPool::new(2)),
            }),
        })
    }

    /// Return the immutable backup identity used for restore-as-new, if any.
    pub fn restore_backup_id(&self) -> Result<Option<String>, PlatformError> {
        self.with_connection(false, |conn| {
            crate::schema_migrations::inspect(conn, crate::schema_migrations::DatabaseKind::Kv)
                .map_err(|_| corrupt())?;
            let value = conn
                .query_row(
                    "SELECT value FROM kv_meta WHERE key = 'restore_backup_id'",
                    [],
                    |row| row.get::<_, Vec<u8>>(0),
                )
                .optional()
                .map_err(map_sql)?;
            value
                .map(|value| {
                    let value = String::from_utf8(value).map_err(|_| corrupt())?;
                    if uuid::Uuid::parse_str(&value)
                        .ok()
                        .is_none_or(|id| id.hyphenated().to_string() != value)
                    {
                        return Err(corrupt());
                    }
                    Ok(value)
                })
                .transpose()
        })
    }

    /// Verify secure path, embedded identity, schema, and quota.
    pub(super) fn verify(&self) -> Result<(), PlatformError> {
        self.with_connection(false, |conn| {
            crate::schema_migrations::inspect(conn, crate::schema_migrations::DatabaseKind::Kv)
                .map_err(|_| corrupt())?;
            verify_identity(conn, self.instance_id, self.resource_id)?;
            verify_schema(conn)?;
            Ok(())
        })
    }

    /// Run `PRAGMA quick_check` and exact identity validation.
    pub fn quick_check(&self) -> Result<(), PlatformError> {
        self.with_connection(false, |conn| {
            crate::schema_migrations::inspect(conn, crate::schema_migrations::DatabaseKind::Kv)
                .map_err(|_| corrupt())?;
            verify_identity(conn, self.instance_id, self.resource_id)?;
            quick_check_conn(conn)
        })
    }

    /// Read one live entry in one SQLite snapshot.
    pub fn get(&self, key: &str, now_ms: i64) -> Result<Option<KvEntry>, PlatformError> {
        let key = validate_key(key)?;
        self.with_connection(false, |conn| {
            let tx = conn.transaction().map_err(map_sql)?;
            let row = tx
                .query_row(
                    "SELECT id, length(value), metadata_json, expires_at_ms
                     FROM kv_entries WHERE key = ?1
                       AND (expires_at_ms IS NULL OR expires_at_ms > ?2)",
                    params![key, now_ms],
                    |row| {
                        Ok((
                            row.get::<_, i64>(0)?,
                            row.get::<_, i64>(1)?,
                            row.get::<_, Option<Vec<u8>>>(2)?,
                            row.get::<_, Option<i64>>(3)?,
                        ))
                    },
                )
                .optional()
                .map_err(map_sql)?;
            let Some((row_id, length, metadata_json, expires_at_ms)) = row else {
                tx.commit().map_err(map_sql)?;
                return Ok(None);
            };
            let length = usize::try_from(length).map_err(|_| corrupt())?;
            if length > KV_MAX_VALUE_BYTES {
                return Err(corrupt());
            }
            validate_stored_metadata(metadata_json.as_deref())?;
            let mut value = vec![0_u8; length];
            {
                let mut blob = tx
                    .blob_open(MAIN_DB, "kv_entries", "value", row_id, true)
                    .map_err(map_sql)?;
                if blob.len() != length {
                    return Err(corrupt());
                }
                blob.read_exact(&mut value).map_err(|_| corrupt())?;
            }
            tx.commit().map_err(map_sql)?;
            Ok(Some(KvEntry {
                value,
                metadata_json,
                expires_at_ms,
            }))
        })
    }

    /// Atomically replace one value using `zeroblob` plus incremental BLOB I/O.
    pub fn put(
        &self,
        key: &str,
        value: &[u8],
        options: &KvPutOptions,
        now_ms: i64,
    ) -> Result<(), PlatformError> {
        let key = validate_key(key)?;
        validate_put_options(options, now_ms)?;
        self.put_validated(
            key,
            value,
            options.metadata_json.as_deref(),
            options.expires_at_ms,
            now_ms,
        )
    }

    /// Persist a live entry exported for backup, allowing valid future TTLs under 60s
    /// and canonicalizing valid JSON metadata before storage.
    pub fn put_backup_entry(
        &self,
        key: &str,
        value: &[u8],
        options: &KvPutOptions,
        now_ms: i64,
    ) -> Result<(), PlatformError> {
        let key = validate_key(key)?;
        let metadata = validate_backup_put_options(options, now_ms)?;
        self.put_validated(
            key,
            value,
            metadata.as_deref(),
            options.expires_at_ms,
            now_ms,
        )
    }

    fn put_validated(
        &self,
        key: Vec<u8>,
        value: &[u8],
        metadata_json: Option<&[u8]>,
        expires_at_ms: Option<i64>,
        now_ms: i64,
    ) -> Result<(), PlatformError> {
        let length = value.len();
        if length > KV_MAX_VALUE_BYTES {
            return Err(value_too_large());
        }
        let length_i64 = i64::try_from(length).map_err(|_| value_too_large())?;
        self.with_connection(true, |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(map_sql)?;
            let existing = tx
                .query_row("SELECT id FROM kv_entries WHERE key = ?1", [&key], |row| {
                    row.get::<_, i64>(0)
                })
                .optional()
                .map_err(map_sql)?;
            let row_id = if let Some(row_id) = existing {
                tx.execute(
                    "UPDATE kv_entries SET value = zeroblob(?1), metadata_json = ?2,
                            expires_at_ms = ?3, updated_at_ms = ?4 WHERE id = ?5",
                    params![length_i64, metadata_json, expires_at_ms, now_ms, row_id,],
                )
                .map_err(map_sql)?;
                row_id
            } else {
                tx.query_row(
                    "INSERT INTO kv_entries
                     (key, value, metadata_json, expires_at_ms, updated_at_ms)
                     VALUES (?1, zeroblob(?2), ?3, ?4, ?5) RETURNING id",
                    params![key, length_i64, metadata_json, expires_at_ms, now_ms,],
                    |row| row.get::<_, i64>(0),
                )
                .map_err(map_sql)?
            };
            {
                let mut blob = tx
                    .blob_open(MAIN_DB, "kv_entries", "value", row_id, false)
                    .map_err(map_sql)?;
                blob.write_all(value).map_err(|_| storage_unavailable())?;
            }
            tx.commit().map_err(map_sql)
        })
    }

    /// List one keyset page ordered strictly by UTF-8 bytes.
    pub fn list(
        &self,
        prefix: &str,
        after_key: Option<&[u8]>,
        limit: u16,
        now_ms: i64,
    ) -> Result<KvListPage, PlatformError> {
        if limit == 0 || limit > KV_MAX_LIST_LIMIT {
            return Err(PlatformError::new(
                ErrorCode::KvInvalidOptions,
                "KV list limit is outside the supported range",
            ));
        }
        if prefix.len() > KV_MAX_KEY_BYTES {
            return Err(PlatformError::new(
                ErrorCode::KvKeyTooLarge,
                "KV list prefix exceeds the 512-byte limit",
            ));
        }
        let lower = prefix.as_bytes().to_vec();
        let upper = prefix_successor(&lower);
        if let Some(after) = after_key
            && (after.len() > KV_MAX_KEY_BYTES || std::str::from_utf8(after).is_err())
        {
            return Err(cursor_invalid());
        }
        self.with_connection(false, |conn| {
            let requested = i64::from(limit) + 1;
            let mut statement = conn
                .prepare(
                    "SELECT key, metadata_json, expires_at_ms FROM kv_entries
                     WHERE key >= ?1 AND (?2 IS NULL OR key < ?2)
                       AND (?3 IS NULL OR key > ?3)
                       AND (expires_at_ms IS NULL OR expires_at_ms > ?4)
                     ORDER BY key LIMIT ?5",
                )
                .map_err(map_sql)?;
            let rows = statement
                .query_map(params![lower, upper, after_key, now_ms, requested], |row| {
                    Ok(KvListRow {
                        key: row.get(0)?,
                        metadata_json: row.get(1)?,
                        expires_at_ms: row.get(2)?,
                    })
                })
                .map_err(map_sql)?;
            let mut page = Vec::new();
            for row in rows {
                let row = row.map_err(map_sql)?;
                if row.key.is_empty()
                    || row.key.len() > KV_MAX_KEY_BYTES
                    || std::str::from_utf8(&row.key).is_err()
                {
                    return Err(corrupt());
                }
                validate_stored_metadata(row.metadata_json.as_deref())?;
                page.push(row);
            }
            let complete = page.len() <= usize::from(limit);
            page.truncate(usize::from(limit));
            Ok(KvListPage {
                rows: page,
                complete,
            })
        })
    }

    /// Run an explicit WAL checkpoint before eviction, deletion, or backup.
    pub fn checkpoint(&self, truncate: bool) -> Result<(), PlatformError> {
        self.with_connection(true, |conn| {
            conn.execute_batch(if truncate {
                "PRAGMA wal_checkpoint(TRUNCATE);"
            } else {
                "PRAGMA wal_checkpoint(PASSIVE);"
            })
            .map_err(map_sql)
        })
    }

    /// Produce a consistent standalone SQLite backup using the online API.
    pub fn online_backup(&self, destination: &Path) -> Result<(), PlatformError> {
        let parent = destination.parent().ok_or_else(invariant)?;
        fs::validate_owned_dir(parent)?;
        fs::ensure_file_secure(destination)?;
        self.with_connection(false, |source| {
            let mut target = Connection::open_with_flags(
                destination,
                OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )
            .map_err(map_sql)?;
            crate::upgrade_preflight::run_sqlite_backup_with_deadline(
                source,
                &mut target,
                Duration::from_secs(60),
                "KV online backup timed out or failed",
            )?;
            quick_check_conn(&target)?;
            verify_identity(&target, self.instance_id, self.resource_id)?;
            drop(target);
            fs::chmod(destination, DATABASE_FILE_MODE)?;
            let file = fs::open_file(destination, false, true)?;
            file.sync_all().map_err(|_| storage_unavailable())?;
            fs::fsync_dir(parent)
        })
    }

    pub(super) fn open_connection(&self) -> Result<Connection, PlatformError> {
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let mut conn = Connection::open_with_flags(&self.path, flags).map_err(map_sql)?;
        conn.busy_timeout(Duration::from_secs(5)).map_err(map_sql)?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = FULL;
             PRAGMA foreign_keys = ON;
             PRAGMA trusted_schema = OFF;
             PRAGMA busy_timeout = 5000;
             PRAGMA wal_autocheckpoint = 1000;
             PRAGMA temp_store = MEMORY;
             PRAGMA cache_size = -8192;",
        )
        .map_err(map_sql)?;
        crate::schema_migrations::migrate(&mut conn, crate::schema_migrations::DatabaseKind::Kv)
            .map_err(|_| corrupt())?;
        Ok(conn)
    }
}
