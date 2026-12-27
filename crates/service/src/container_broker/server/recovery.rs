//! Revoke orphaned private grants before a qualified Broker accepts new callers.

use super::*;

pub(super) async fn revoke(
    engine: &Engine,
    keys: &BTreeSet<String>,
    journal: &super::super::journal::Journal,
    sidecar_image: &str,
) -> Result<(), PlatformError> {
    for key in keys {
        if journal.contains(key)? {
            continue;
        }
        let name = format!("{key}-proxy");
        let (status, value) = engine
            .json(
                Method::GET,
                &format!("/containers/{name}/json"),
                Value::Null,
            )
            .await?;
        if status == 404 {
            continue;
        }
        if status != 200
            || value
                .get("Id")
                .and_then(Value::as_str)
                .is_none_or(|id| !opaque(id))
            || value.get("Image").and_then(Value::as_str) != Some(sidecar_image)
        {
            return Err(invalid());
        }
        let labels = value
            .pointer("/Config/Labels")
            .and_then(Value::as_object)
            .ok_or_else(invalid)?;
        if labels
            .get("dev.open-compute.container.lease")
            .and_then(Value::as_str)
            != Some(key)
            || labels
                .get("dev.open-compute.container.role")
                .and_then(Value::as_str)
                != Some("proxy")
            || ["owner", "start", "contract", "manifest"]
                .iter()
                .any(|suffix| {
                    labels
                        .get(&format!("dev.open-compute.container.{suffix}"))
                        .and_then(Value::as_str)
                        .is_none_or(|value| !opaque(value))
                })
        {
            return Err(invalid());
        }
        let host = value
            .get("HostConfig")
            .and_then(Value::as_object)
            .ok_or_else(invalid)?;
        if host.get("NetworkMode").and_then(Value::as_str) != Some("bridge")
            || host.get("CapAdd") != Some(&json!(["NET_ADMIN"]))
            || host
                .get("Privileged")
                .is_some_and(|value| value != &json!(false))
            || host.get("PidMode").is_some_and(|value| value != &json!(""))
            || [
                "Binds",
                "Mounts",
                "VolumesFrom",
                "Devices",
                "DeviceRequests",
            ]
            .iter()
            .any(|field| {
                host.get(*field)
                    .is_some_and(|value| !value.is_null() && value != &json!([]))
            })
            || value
                .get("Mounts")
                .is_some_and(|value| !value.is_null() && value != &json!([]))
        {
            return Err(invalid());
        }
        journal.begin(key)?;
        // These unpublished tokens revoke both previous control and callback grants.
        super::super::credentials::install(
            engine,
            &name,
            &super::super::BrokerControlCredentials::generate()?,
        )
        .await?;
        journal.clear(key)?;
    }
    Ok(())
}

pub(in crate::container_broker) async fn reconcile_qualification_probes(
    engine: &Engine,
    journal: &super::super::journal::Journal,
) -> Result<(), PlatformError> {
    for entry in journal.probe_entries()? {
        reconcile_qualification_probe(engine, journal, &entry).await?;
    }
    Ok(())
}

const PROBE_UNKNOWN_CREATE_GRACE: std::time::Duration = std::time::Duration::from_secs(125);

pub(in crate::container_broker) async fn reconcile_qualification_probe(
    engine: &Engine,
    journal: &super::super::journal::Journal,
    entry: &super::super::journal::ProbeJournalEntry,
) -> Result<(), PlatformError> {
    entry.validate(journal.broker_id())?;
    let name = &entry.container_name;
    let (status, value) = engine
        .json(
            Method::GET,
            &format!("/containers/{name}/json"),
            Value::Null,
        )
        .await?;
    if status == 404 {
        // Keep unresolved create intent until the bounded grace window expires so an
        // in-flight Docker create becoming visible right after a `404` is still fenced.
        if journal.probe_age(&entry.probe_id)? >= PROBE_UNKNOWN_CREATE_GRACE {
            journal.clear_probe(&entry.probe_id)?;
        }
        return Ok(());
    }
    if status != 200 {
        return Err(invalid());
    }
    let id = verify_qualification_probe(&value, entry, journal.broker_id())?;
    let (removed, _) = engine
        .json(
            Method::DELETE,
            &format!("/containers/{id}?force=true"),
            Value::Null,
        )
        .await?;
    if !matches!(removed, 204 | 404) {
        return Err(invalid());
    }
    for identity in [name.as_str(), id.as_str()] {
        let (status, _) = engine
            .json(
                Method::GET,
                &format!("/containers/{identity}/json"),
                Value::Null,
            )
            .await?;
        if status != 404 {
            return Err(invalid());
        }
    }
    journal.clear_probe(&entry.probe_id)?;
    Ok(())
}

pub(in crate::container_broker) fn verify_qualification_probe(
    value: &Value,
    entry: &super::super::journal::ProbeJournalEntry,
    expected_broker_id: &str,
) -> Result<String, PlatformError> {
    use super::super::journal::{
        PROBE_LABEL_BROKER, PROBE_LABEL_ID, PROBE_LABEL_ROLE, QualificationProbeRole,
    };
    entry.validate(expected_broker_id)?;
    let id = value
        .get("Id")
        .and_then(Value::as_str)
        .filter(|id| opaque(id))
        .ok_or_else(invalid)?;
    if value.get("Name").and_then(Value::as_str)
        != Some(format!("/{}", entry.container_name).as_str())
        || value.get("Image").and_then(Value::as_str) != Some(entry.image.as_str())
    {
        return Err(invalid());
    }
    let labels = value
        .pointer("/Config/Labels")
        .and_then(Value::as_object)
        .ok_or_else(invalid)?;
    if labels.get(PROBE_LABEL_ID).and_then(Value::as_str) != Some(entry.probe_id.as_str())
        || labels.get(PROBE_LABEL_ROLE).and_then(Value::as_str) != Some(entry.role.as_str())
        || labels.get(PROBE_LABEL_BROKER).and_then(Value::as_str) != Some(expected_broker_id)
    {
        return Err(invalid());
    }
    let host = value
        .get("HostConfig")
        .and_then(Value::as_object)
        .ok_or_else(invalid)?;
    let log_config_ok = host
        .get("LogConfig")
        .and_then(Value::as_object)
        .is_some_and(|log| {
            log.get("Type").and_then(Value::as_str) == Some("none")
                && log
                    .get("Config")
                    .is_none_or(|cfg| cfg.is_null() || cfg == &json!({}))
        });
    if !log_config_ok
        || host
            .get("Privileged")
            .is_some_and(|value| value != &json!(false))
        || host.get("PidMode").is_some_and(|value| value != &json!(""))
        || ["Binds", "Devices", "VolumesFrom", "DeviceRequests"]
            .iter()
            .any(|field| {
                host.get(*field)
                    .is_some_and(|value| !value.is_null() && value != &json!([]))
            })
        || host.get("NanoCpus").and_then(Value::as_u64) != Some(entry.resources.cpu_nanos)
        || host.get("Memory").and_then(Value::as_u64) != Some(entry.resources.memory_bytes)
        || host.get("MemorySwap").and_then(Value::as_u64) != Some(entry.resources.memory_bytes)
        || host.get("PidsLimit").and_then(Value::as_u64) != Some(u64::from(entry.resources.pids))
        || host.get("StorageOpt") != Some(&json!({"size": entry.resources.disk_bytes.to_string()}))
        || host.get("Ulimits")
            != Some(&json!([{
                "Name": "nofile",
                "Soft": entry.resources.open_files,
                "Hard": entry.resources.open_files
            }]))
    {
        return Err(invalid());
    }
    match entry.role {
        QualificationProbeRole::Resource => {
            let helper_volume = entry.helper_volume.as_deref().ok_or_else(invalid)?;
            if host.get("NetworkMode").and_then(Value::as_str) != Some("none")
                || host.get("Tmpfs") != Some(&policy::run_tmpfs(entry.resources.memory_bytes))
                || host.get("SecurityOpt") != Some(&json!(["no-new-privileges:true"]))
                || host
                    .get("CapAdd")
                    .is_some_and(|value| !value.is_null() && value != &json!([]))
            {
                return Err(invalid());
            }
            super::super::helper::verify_mounts(value, helper_volume)?;
        }
        QualificationProbeRole::Sidecar => {
            let lease_key = entry
                .container_name
                .strip_suffix("-proxy")
                .filter(|key| opaque(key))
                .ok_or_else(invalid)?;
            if labels
                .get("dev.open-compute.container.lease")
                .and_then(Value::as_str)
                != Some(lease_key)
                || labels
                    .get("dev.open-compute.container.role")
                    .and_then(Value::as_str)
                    != Some("proxy")
                || host.get("NetworkMode").and_then(Value::as_str) != Some("bridge")
                || host.get("PublishAllPorts") != Some(&json!(true))
                || host.get("CapAdd") != Some(&json!(["NET_ADMIN"]))
                || host
                    .get("Tmpfs")
                    .is_some_and(|value| !value.is_null() && value != &json!({}))
                || host
                    .get("Mounts")
                    .is_some_and(|value| !value.is_null() && value != &json!([]))
                || value
                    .get("Mounts")
                    .is_some_and(|value| !value.is_null() && value != &json!([]))
            {
                return Err(invalid());
            }
        }
    }
    Ok(id.to_owned())
}
