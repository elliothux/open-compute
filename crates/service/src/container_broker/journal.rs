//! Durable non-secret fences for uncertain credential writes, proxy removals, captures, and qualification probes.

use super::contract::{image_id, invalid, opaque};
use open_compute_core::{PlatformError, containers::ContainerResources};
use open_compute_storage::{fs, lock::InspectLock};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::Read as _,
    path::{Path, PathBuf},
    sync::Mutex,
};
#[cfg(unix)]
use std::{fs::OpenOptions, os::unix::fs::OpenOptionsExt};

pub(super) const PROBE_LABEL_ID: &str = "dev.open-compute.qualification.probe";
pub(super) const PROBE_LABEL_ROLE: &str = "dev.open-compute.qualification.role";
pub(super) const PROBE_LABEL_BROKER: &str = "dev.open-compute.qualification.broker";

const MAX_PROBE_JOURNAL_BYTES: u64 = 8 * 1024;
const MAX_PENDING_PROBES: usize = 64;

pub(super) const RESOURCE_PROBE_RESOURCES: ContainerResources = ContainerResources {
    cpu_nanos: 62_500_000,
    memory_bytes: 67_108_864,
    disk_bytes: 16_777_216,
    pids: 16,
    open_files: 64,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum QualificationProbeRole {
    Resource,
    Sidecar,
}

impl QualificationProbeRole {
    pub(super) const fn as_str(self) -> &'static str {
        match self {
            Self::Resource => "resource",
            Self::Sidecar => "sidecar",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct ProbeJournalEntry {
    pub(super) version: u8,
    pub(super) probe_id: String,
    pub(super) broker_id: String,
    pub(super) role: QualificationProbeRole,
    pub(super) container_name: String,
    pub(super) image: String,
    pub(super) resources: ContainerResources,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) helper_volume: Option<String>,
}

impl ProbeJournalEntry {
    pub(super) fn validate(&self, expected_broker_id: &str) -> Result<(), PlatformError> {
        if self.version != 1
            || !opaque(&self.probe_id)
            || !opaque(&self.broker_id)
            || self.broker_id != expected_broker_id
            || !image_id(&self.image)
        {
            return Err(invalid());
        }
        match self.role {
            QualificationProbeRole::Resource => {
                let valid_name = self
                    .container_name
                    .strip_prefix("oc-qualification-")
                    .is_some_and(|suffix| uuid::Uuid::parse_str(suffix).is_ok());
                let valid_volume = self
                    .helper_volume
                    .as_deref()
                    .is_some_and(super::helper::volume_name);
                if !valid_name || !valid_volume || self.resources != RESOURCE_PROBE_RESOURCES {
                    return Err(invalid());
                }
            }
            QualificationProbeRole::Sidecar => {
                let valid_name = self
                    .container_name
                    .strip_suffix("-proxy")
                    .is_some_and(opaque);
                if !valid_name || self.helper_volume.is_some() {
                    return Err(invalid());
                }
                self.resources.validate(self.resources)?;
            }
        }
        Ok(())
    }
}

pub(super) struct Journal {
    directory: PathBuf,
    broker_id: String,
    pending: Mutex<BTreeSet<String>>,
    probe_pending: Mutex<BTreeMap<String, ProbeJournalEntry>>,
    _lock: InspectLock,
}

impl Journal {
    pub(super) fn open(directory: &Path, maximum: u32) -> Result<Self, PlatformError> {
        #[cfg(unix)]
        super::socket::validate_directory(directory, rustix::process::getuid().as_raw())?;
        #[cfg(windows)]
        super::socket::validate_directory(directory)?;
        let broker_id = compute_broker_id(directory)?;
        let lock_path = directory.join("broker.lock");
        #[cfg(unix)]
        let lock_create = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&lock_path);
        #[cfg(windows)]
        let lock_create = open_compute_host::open_regular_nofollow(&lock_path, true, true, true);
        match lock_create {
            Ok(file) => {
                file.sync_all().map_err(|_| invalid())?;
                sync(directory)?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(_) => return Err(invalid()),
        }
        fs::validate_owned_file(&lock_path)?;
        let lock = InspectLock::try_acquire(&lock_path)?.ok_or_else(invalid)?;
        let mut pending = BTreeSet::new();
        let mut probe_pending = BTreeMap::new();
        let mut removed_stale_temp = false;
        for entry in std::fs::read_dir(directory).map_err(|_| invalid())? {
            let entry = entry.map_err(|_| invalid())?;
            let name = entry.file_name();
            let name = name.to_str().ok_or_else(invalid)?;
            if name == "broker.lock" {
                continue;
            }
            if is_atomic_temp_name(name) {
                let path = entry.path();
                let meta = std::fs::symlink_metadata(&path).map_err(|_| invalid())?;
                if !meta.file_type().is_file() {
                    return Err(invalid());
                }
                fs::validate_owned_file(&path)?;
                std::fs::remove_file(&path).map_err(|_| invalid())?;
                removed_stale_temp = true;
                continue;
            }
            if let Some(probe_id) = name.strip_prefix("probe-pending-").filter(|id| opaque(id)) {
                fs::validate_owned_file(&entry.path())?;
                let file = open_regular_readonly(&entry.path())?;
                let mut content = Vec::new();
                file.take(MAX_PROBE_JOURNAL_BYTES + 1)
                    .read_to_end(&mut content)
                    .map_err(|_| invalid())?;
                if content.len() as u64 > MAX_PROBE_JOURNAL_BYTES
                    || probe_pending.len() >= MAX_PENDING_PROBES
                {
                    return Err(invalid());
                }
                let record: ProbeJournalEntry =
                    serde_json::from_slice(&content).map_err(|_| invalid())?;
                if record.probe_id != probe_id {
                    return Err(invalid());
                }
                record.validate(&broker_id)?;
                probe_pending.insert(probe_id.to_owned(), record);
                continue;
            }
            let key = name
                .strip_prefix("pending-")
                .filter(|key| opaque(key))
                .ok_or_else(invalid)?;
            fs::validate_owned_file(&entry.path())?;
            let file = open_regular_readonly(&entry.path())?;
            let mut content = Vec::with_capacity(4);
            file.take(4)
                .read_to_end(&mut content)
                .map_err(|_| invalid())?;
            if content != b"v1\n" || pending.len() >= maximum as usize {
                return Err(invalid());
            }
            pending.insert(key.to_owned());
        }
        if removed_stale_temp {
            sync(directory)?;
        }
        Ok(Self {
            directory: directory.to_owned(),
            broker_id,
            pending: Mutex::new(pending),
            probe_pending: Mutex::new(probe_pending),
            _lock: lock,
        })
    }

    pub(super) fn broker_id(&self) -> &str {
        &self.broker_id
    }

    pub(super) fn keys(&self) -> Result<BTreeSet<String>, PlatformError> {
        Ok(self.pending.lock().map_err(|_| invalid())?.clone())
    }

    pub(super) fn contains(&self, key: &str) -> Result<bool, PlatformError> {
        Ok(self.pending.lock().map_err(|_| invalid())?.contains(key))
    }

    pub(super) fn begin(&self, key: &str) -> Result<(), PlatformError> {
        if !opaque(key) {
            return Err(invalid());
        }
        let mut pending = self.pending.lock().map_err(|_| invalid())?;
        if pending.contains(key) {
            return Err(invalid());
        }
        // This durable marker must precede the first engine write byte.
        fs::atomic_write(&self.directory.join(format!("pending-{key}")), b"v1\n")?;
        pending.insert(key.to_owned());
        Ok(())
    }

    pub(super) fn clear(&self, key: &str) -> Result<(), PlatformError> {
        let mut pending = self.pending.lock().map_err(|_| invalid())?;
        if pending.contains(key) {
            let path = self.directory.join(format!("pending-{key}"));
            fs::validate_owned_file(&path)?;
            std::fs::remove_file(path).map_err(|_| invalid())?;
            sync(&self.directory)?;
            pending.remove(key);
        }
        Ok(())
    }

    pub(super) fn probe_entries(&self) -> Result<Vec<ProbeJournalEntry>, PlatformError> {
        Ok(self
            .probe_pending
            .lock()
            .map_err(|_| invalid())?
            .values()
            .cloned()
            .collect())
    }

    pub(super) fn begin_probe(&self, entry: &ProbeJournalEntry) -> Result<(), PlatformError> {
        entry.validate(&self.broker_id)?;
        let mut pending = self.probe_pending.lock().map_err(|_| invalid())?;
        if pending.contains_key(&entry.probe_id) || pending.len() >= MAX_PENDING_PROBES {
            return Err(invalid());
        }
        let bytes = serde_json::to_vec(entry).map_err(|_| invalid())?;
        if bytes.len() as u64 > MAX_PROBE_JOURNAL_BYTES {
            return Err(invalid());
        }
        // Durable probe intent must be written and fsynced before /containers/create.
        let path = self
            .directory
            .join(format!("probe-pending-{}", entry.probe_id));
        fs::atomic_write(&path, &bytes)?;
        sync(&self.directory)?;
        pending.insert(entry.probe_id.clone(), entry.clone());
        Ok(())
    }

    pub(super) fn probe_age(&self, probe_id: &str) -> Result<std::time::Duration, PlatformError> {
        if !opaque(probe_id) {
            return Err(invalid());
        }
        let path = self.directory.join(format!("probe-pending-{probe_id}"));
        let modified = std::fs::symlink_metadata(&path)
            .and_then(|meta| meta.modified())
            .map_err(|_| invalid())?;
        Ok(std::time::SystemTime::now()
            .duration_since(modified)
            .unwrap_or_default())
    }

    pub(super) fn clear_probe(&self, probe_id: &str) -> Result<(), PlatformError> {
        if !opaque(probe_id) {
            return Err(invalid());
        }
        let mut pending = self.probe_pending.lock().map_err(|_| invalid())?;
        if pending.contains_key(probe_id) {
            let path = self.directory.join(format!("probe-pending-{probe_id}"));
            fs::validate_owned_file(&path)?;
            std::fs::remove_file(path).map_err(|_| invalid())?;
            sync(&self.directory)?;
            pending.remove(probe_id);
        }
        Ok(())
    }
}

fn open_regular_readonly(path: &Path) -> Result<File, PlatformError> {
    #[cfg(unix)]
    let file = {
        let fd = rustix::fs::open(
            path,
            rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::CLOEXEC,
            rustix::fs::Mode::empty(),
        )
        .map_err(|_| invalid())?;
        File::from(fd)
    };
    #[cfg(windows)]
    let file = open_compute_host::open_regular_nofollow(path, false, false, false)
        .map_err(|_| invalid())?;
    let metadata = file.metadata().map_err(|_| invalid())?;
    if open_compute_host::is_reparse_point(&metadata) || !metadata.is_file() {
        return Err(invalid());
    }
    Ok(file)
}

fn is_atomic_temp_name(name: &str) -> bool {
    name.strip_prefix(".tmp-")
        .and_then(|suffix| uuid::Uuid::parse_str(suffix).ok().map(|id| (suffix, id)))
        .is_some_and(|(suffix, id)| id.hyphenated().to_string() == suffix)
}

fn compute_broker_id(directory: &Path) -> Result<String, PlatformError> {
    let canonical = std::fs::canonicalize(directory).map_err(|_| invalid())?;
    let mut hasher = Sha256::new();
    hasher.update(b"open-compute-broker-qualification-v1\0");
    hasher.update(canonical.to_string_lossy().as_bytes());
    Ok(hex::encode(hasher.finalize()))
}

fn sync(directory: &Path) -> Result<(), PlatformError> {
    #[cfg(unix)]
    {
        File::open(directory)
            .and_then(|file| file.sync_all())
            .map_err(|_| invalid())
    }
    #[cfg(windows)]
    {
        open_compute_host::sync_dir(directory).map_err(|_| invalid())
    }
}
