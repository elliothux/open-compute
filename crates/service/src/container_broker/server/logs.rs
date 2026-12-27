//! Private bounded container stdout/stderr log collection endpoint.

use super::*;
use crate::container_broker::contract::{BrokerContainerLogs, BrokerLogsQuery};

pub(super) async fn collect(
    state: &BrokerState,
    request: Request,
    path: &str,
) -> Result<Response<Body>, PlatformError> {
    let key = path
        .strip_prefix("/open-compute/v1/leases/")
        .and_then(|rest| rest.strip_suffix("/logs"))
        .filter(|key| opaque(key))
        .ok_or_else(invalid)?;
    let query = parse_query(request.uri().query())?;
    query.validate()?;
    let entry = state
        .leases
        .lock()
        .await
        .get(key)
        .cloned()
        .ok_or_else(invalid)?;
    let (lease, startup) = {
        let entry = entry.lock().await;
        if !entry.lease.observability_logs {
            return Err(invalid());
        }
        (entry.lease.clone(), entry.startup.clone())
    };
    let Some((id, _)) = verify_existing(state, key, &lease, &startup).await? else {
        return response(
            200,
            serde_json::to_vec(&BrokerContainerLogs {
                entries: Vec::new(),
                truncated: false,
            })
            .map_err(|_| invalid())?,
        );
    };
    let engine_path = {
        let mut params = url::form_urlencoded::Serializer::new(String::new());
        params.append_pair("stdout", "1");
        params.append_pair("stderr", "1");
        params.append_pair("timestamps", "1");
        params.append_pair("follow", "0");
        if let Some(since) = query.since {
            let formatted = match query.since_ns.filter(|ns| *ns > 0) {
                Some(ns) => format!("{since}.{ns:09}"),
                None => since.to_string(),
            };
            params.append_pair("since", &formatted);
        }
        if let Some(tail) = query.tail {
            params.append_pair("tail", &tail.to_string());
        }
        format!("/containers/{id}/logs?{}", params.finish())
    };
    let engine_response = state
        .engine
        .send(Method::GET, &engine_path, Vec::new(), false)
        .await?;
    let status = engine_response.status().as_u16();
    if status == 404 {
        return response(
            200,
            serde_json::to_vec(&BrokerContainerLogs {
                entries: Vec::new(),
                truncated: false,
            })
            .map_err(|_| invalid())?,
        );
    }
    if status != 200 {
        return Err(invalid());
    }
    let (entries, truncated) =
        super::super::logs::demux_engine_response(engine_response, &query).await?;
    response(
        200,
        serde_json::to_vec(&BrokerContainerLogs { entries, truncated }).map_err(|_| invalid())?,
    )
}

fn parse_query(raw: Option<&str>) -> Result<BrokerLogsQuery, PlatformError> {
    let mut query = BrokerLogsQuery::default();
    let Some(raw) = raw else {
        return Ok(query);
    };
    let mut seen = BTreeSet::new();
    for (key, value) in url::form_urlencoded::parse(raw.as_bytes()) {
        if !seen.insert(key.clone().into_owned()) {
            return Err(invalid());
        }
        match key.as_ref() {
            "since" => {
                query.since = Some(value.parse::<i64>().map_err(|_| invalid())?);
            }
            "since_ns" => {
                query.since_ns = Some(value.parse::<u32>().map_err(|_| invalid())?);
            }
            "tail" => {
                query.tail = Some(value.parse::<u32>().map_err(|_| invalid())?);
            }
            "max_bytes" => {
                query.max_bytes = Some(value.parse::<usize>().map_err(|_| invalid())?);
            }
            "max_lines" => {
                query.max_lines = Some(value.parse::<usize>().map_err(|_| invalid())?);
            }
            _ => return Err(invalid()),
        }
    }
    Ok(query)
}
