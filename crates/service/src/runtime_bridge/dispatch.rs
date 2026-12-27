//! Bounded streaming dispatch into the current stock-workerd generation.

use super::*;

impl WorkerdTransport {
    pub(super) async fn send(
        &self,
        target: DispatchTarget,
        mut request: Request,
        validation: bool,
        durable_object_class: bool,
        probe: bool,
    ) -> Result<Response, PlatformError> {
        let mut endpoint = self.ensure_endpoint().await?;
        let mut work_guard = endpoint.work_guard.take();
        let websocket = match websocket::WebSocketHandshake::capture(&mut request) {
            Ok(value) => value,
            Err(status) => return Ok(status.into_response()),
        };
        let (parts, body) = request.into_parts();
        if body.size_hint().lower() > self.max_request_body as u64
            || parts
                .headers
                .get(header::CONTENT_LENGTH)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.parse::<u64>().ok())
                .is_some_and(|length| length > self.max_request_body as u64)
        {
            return Ok(StatusCode::PAYLOAD_TOO_LARGE.into_response());
        }
        let mut execution_pin = if validation {
            None
        } else {
            self.version_pins
                .as_ref()
                .map(|pins| pins.pin(target.version_id))
                .transpose()?
        };
        let original_method = parts.method.as_str().to_owned();
        let original_url = if validation {
            "https://validation.invalid/".to_owned()
        } else {
            original_url(
                &parts.headers,
                &parts.uri,
                parts.extensions.get::<TrustedOrigin>(),
            )?
        };
        let mut headers = sanitize_tenant_headers(parts.headers);
        if websocket.is_some() {
            headers.insert(header::UPGRADE, HeaderValue::from_static("websocket"));
            headers.insert(header::CONNECTION, HeaderValue::from_static("upgrade"));
        }
        insert_header(
            &mut headers,
            "x-open-compute-instance-id",
            &target.instance_id.to_string(),
        )?;
        insert_header(
            &mut headers,
            "x-open-compute-worker-id",
            &target.worker_id.to_string(),
        )?;
        insert_header(
            &mut headers,
            "x-open-compute-version-id",
            &target.version_id.to_string(),
        )?;
        insert_header(
            &mut headers,
            "x-open-compute-loader-key",
            &target.loader_key(),
        )?;
        insert_header(
            &mut headers,
            "x-open-compute-worker-code-sha256",
            &target.worker_code_sha256,
        )?;
        insert_header(
            &mut headers,
            "x-open-compute-route-generation",
            &target.route_generation.to_string(),
        )?;
        insert_header(
            &mut headers,
            "x-open-compute-request-id",
            &target.request_id.to_string(),
        )?;
        insert_header(
            &mut headers,
            "x-open-compute-original-method",
            &original_method,
        )?;
        insert_header(&mut headers, "x-open-compute-original-url", &original_url)?;
        if let Some(entrypoint) = &target.entrypoint {
            insert_header(&mut headers, "x-open-compute-entrypoint", entrypoint)?;
        }
        let uri: Uri = format!(
            "http://runtime{}",
            if durable_object_class {
                "/internal/validate-do"
            } else if probe {
                "/internal/probe"
            } else if validation {
                "/internal/validate"
            } else {
                "/internal/dispatch"
            }
        )
        .parse()
        .map_err(|_| runtime_unavailable())?;
        let mut internal =
            hyper::Request::new(Body::new(Limited::new(body, self.max_request_body)));
        *internal.method_mut() = if websocket.is_some() {
            Method::GET
        } else {
            Method::POST
        };
        *internal.uri_mut() = uri;
        *internal.headers_mut() = headers;
        let mut dispatch_slot = if !validation && !probe && !durable_object_class {
            match (work_guard.take(), self.service_invocations.clone()) {
                (Some(guard), Some(registry)) => {
                    let request_id = target.request_id.to_string();
                    match registry.begin_dispatch(request_id.clone(), endpoint.startup_id, guard) {
                        Some(returned) => {
                            work_guard = Some(returned);
                            None
                        }
                        None => Some(DispatchSlotGuard {
                            registry,
                            request_id,
                            active: true,
                        }),
                    }
                }
                (guard, _) => {
                    work_guard = guard;
                    None
                }
            }
        } else {
            None
        };
        let mut response = match tokio::time::timeout(
            RESPONSE_HEADER_TIMEOUT,
            self.request_endpoint(&endpoint.ingress, internal),
        )
        .await
        {
            Ok(Ok(response)) => response,
            Ok(Err(error)) if request_body_limit_error(error.as_ref()) => {
                return Ok(StatusCode::PAYLOAD_TOO_LARGE.into_response());
            }
            Ok(Err(_)) | Err(_) => return Err(runtime_unavailable()),
        };
        let upgraded = response.status() == StatusCode::SWITCHING_PROTOCOLS;
        let wait_until_pending = !upgraded
            && response
                .headers()
                .get("x-open-compute-wait-until-pending")
                .is_some_and(|value| value == "1");
        let service_websocket_handoffs = service_websocket_handoff_handles(response.headers())?;
        if !upgraded && !service_websocket_handoffs.is_empty() {
            return Err(runtime_unavailable());
        }
        let service_websocket_lease = if service_websocket_handoffs.is_empty() {
            None
        } else {
            Some(
                self.service_invocations
                    .as_ref()
                    .ok_or_else(runtime_unavailable)?
                    .activate_websocket_handoffs(&service_websocket_handoffs)?,
            )
        };
        if upgraded {
            let ws_guard = work_guard.take().or_else(|| {
                dispatch_slot
                    .as_mut()
                    .and_then(DispatchSlotGuard::take_work_guard)
            });
            websocket.ok_or_else(runtime_unavailable)?.connect(
                &mut response,
                service_websocket_lease,
                execution_pin.take(),
                ws_guard,
            )?;
        }
        let (mut parts, body) = response.into_parts();
        let loader_outcome = parts
            .headers
            .get("x-open-compute-loader-outcome")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| match value {
                "cold" => Some(LoaderOutcome::Cold),
                "warm" => Some(LoaderOutcome::Warm),
                _ => None,
            });
        let asset_representation_length = if original_method == Method::HEAD.as_str() {
            parts
                .headers
                .get("x-open-compute-asset-representation-length")
                .cloned()
        } else {
            None
        };
        sanitize_response_headers(&mut parts.headers);
        if upgraded {
            parts
                .headers
                .insert(header::UPGRADE, HeaderValue::from_static("websocket"));
            parts
                .headers
                .insert(header::CONNECTION, HeaderValue::from_static("upgrade"));
        }
        if let Some(length) = asset_representation_length {
            parts.headers.insert(header::CONTENT_LENGTH, length);
        }
        if let Some(outcome) = loader_outcome {
            parts.extensions.insert(outcome);
        }
        let response = Response::from_parts(parts, Body::new(body));
        let response = match execution_pin {
            Some(pin) => pin_response(response, pin),
            None => response,
        };
        if wait_until_pending && let Some(mut slot) = dispatch_slot.take() {
            slot.active = false;
            return Ok(guard_dispatch_response(
                response,
                slot.registry.clone(),
                slot.request_id.clone(),
            ));
        }
        let body_guard = work_guard.or_else(|| {
            dispatch_slot
                .as_mut()
                .and_then(DispatchSlotGuard::take_work_guard)
        });
        Ok(match body_guard {
            Some(guard) => guard_response(response, guard),
            None => response,
        })
    }
}

struct DispatchSlotGuard {
    registry: crate::service_invocations::ServiceInvocationRegistry,
    request_id: String,
    active: bool,
}

impl DispatchSlotGuard {
    fn take_work_guard(&mut self) -> Option<open_compute_runtime::ActiveWorkGuard> {
        if !self.active {
            return None;
        }
        self.active = false;
        self.registry.take_dispatch_guard(&self.request_id)
    }
}

impl Drop for DispatchSlotGuard {
    fn drop(&mut self) {
        if self.active {
            let _ = self.registry.take_dispatch_guard(&self.request_id);
        }
    }
}

struct DispatchBodyGuard {
    registry: crate::service_invocations::ServiceInvocationRegistry,
    request_id: String,
}

impl Drop for DispatchBodyGuard {
    fn drop(&mut self) {
        self.registry.finish_dispatch_body(&self.request_id);
    }
}

struct DispatchGuardedBody {
    inner: Body,
    body_guard: Option<DispatchBodyGuard>,
}

impl hyper::body::Body for DispatchGuardedBody {
    type Data = bytes::Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<hyper::body::Frame<Self::Data>, Self::Error>>> {
        let frame = Pin::new(&mut self.inner).poll_frame(cx);
        let finished = match &frame {
            std::task::Poll::Ready(None | Some(Err(_))) => true,
            std::task::Poll::Ready(Some(Ok(_))) => self.inner.is_end_stream(),
            std::task::Poll::Pending => false,
        };
        if finished {
            self.body_guard.take();
        }
        frame
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> hyper::body::SizeHint {
        self.inner.size_hint()
    }
}

fn guard_dispatch_response(
    response: Response,
    registry: crate::service_invocations::ServiceInvocationRegistry,
    request_id: String,
) -> Response {
    if response.body().is_end_stream() {
        registry.finish_dispatch_body(&request_id);
        return response;
    }
    let (parts, body) = response.into_parts();
    Response::from_parts(
        parts,
        Body::new(DispatchGuardedBody {
            inner: body,
            body_guard: Some(DispatchBodyGuard {
                registry,
                request_id,
            }),
        }),
    )
}

struct GuardedBody {
    inner: Body,
    work_guard: Option<open_compute_runtime::ActiveWorkGuard>,
}

impl hyper::body::Body for GuardedBody {
    type Data = bytes::Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<hyper::body::Frame<Self::Data>, Self::Error>>> {
        let frame = Pin::new(&mut self.inner).poll_frame(cx);
        let finished = match &frame {
            std::task::Poll::Ready(None | Some(Err(_))) => true,
            std::task::Poll::Ready(Some(Ok(_))) => self.inner.is_end_stream(),
            std::task::Poll::Pending => false,
        };
        if finished {
            self.work_guard.take();
        }
        frame
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> hyper::body::SizeHint {
        self.inner.size_hint()
    }
}

fn guard_response(
    response: Response,
    work_guard: open_compute_runtime::ActiveWorkGuard,
) -> Response {
    if response.body().is_end_stream() {
        return response;
    }
    let (parts, body) = response.into_parts();
    Response::from_parts(
        parts,
        Body::new(GuardedBody {
            inner: body,
            work_guard: Some(work_guard),
        }),
    )
}

struct PinnedBody {
    inner: Body,
    pin: Option<open_compute_workers::VersionPin>,
}

impl hyper::body::Body for PinnedBody {
    type Data = bytes::Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<hyper::body::Frame<Self::Data>, Self::Error>>> {
        let frame = Pin::new(&mut self.inner).poll_frame(cx);
        let finished = match &frame {
            std::task::Poll::Ready(None | Some(Err(_))) => true,
            std::task::Poll::Ready(Some(Ok(_))) => self.inner.is_end_stream(),
            std::task::Poll::Pending => false,
        };
        if finished {
            self.pin.take();
        }
        frame
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> hyper::body::SizeHint {
        self.inner.size_hint()
    }
}

pub(crate) fn pin_response(response: Response, pin: open_compute_workers::VersionPin) -> Response {
    let (parts, body) = response.into_parts();
    Response::from_parts(
        parts,
        Body::new(PinnedBody {
            inner: body,
            pin: Some(pin),
        }),
    )
}

fn service_websocket_handoff_handles(headers: &HeaderMap) -> Result<Vec<String>, PlatformError> {
    let values = headers
        .get_all(SERVICE_WEBSOCKET_HANDOFF_HEADER)
        .iter()
        .collect::<Vec<_>>();
    if values.is_empty() {
        return Ok(Vec::new());
    }
    if values.len() != 1 {
        return Err(runtime_unavailable());
    }
    let handles = values[0]
        .to_str()
        .map_err(|_| runtime_unavailable())?
        .split(',')
        .map(str::to_owned)
        .collect::<Vec<_>>();
    if handles.is_empty() || handles.len() > 16 {
        return Err(runtime_unavailable());
    }
    let mut unique = HashSet::with_capacity(handles.len());
    for handle in &handles {
        let parsed = uuid::Uuid::parse_str(handle).map_err(|_| runtime_unavailable())?;
        if parsed.get_version_num() != 7
            || parsed.to_string() != *handle
            || !unique.insert(handle.as_str())
        {
            return Err(runtime_unavailable());
        }
    }
    Ok(handles)
}

pub(super) fn request_body_limit_error(mut error: &(dyn std::error::Error + 'static)) -> bool {
    loop {
        if error.is::<http_body_util::LengthLimitError>() {
            return true;
        }
        let Some(source) = error.source() else {
            return false;
        };
        error = source;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_websocket_handoff_header_is_strict_and_bounded() {
        let first = uuid::Uuid::now_v7().to_string();
        let second = uuid::Uuid::now_v7().to_string();
        let mut headers = HeaderMap::new();
        assert!(
            service_websocket_handoff_handles(&headers)
                .unwrap()
                .is_empty()
        );
        headers.insert(
            SERVICE_WEBSOCKET_HANDOFF_HEADER,
            HeaderValue::from_str(&format!("{first},{second}")).unwrap(),
        );
        assert_eq!(
            service_websocket_handoff_handles(&headers).unwrap(),
            vec![first.clone(), second]
        );

        for invalid in [
            first.to_uppercase(),
            format!("{first},{first}"),
            String::new(),
        ] {
            headers.insert(
                SERVICE_WEBSOCKET_HANDOFF_HEADER,
                HeaderValue::from_str(&invalid).unwrap(),
            );
            assert!(service_websocket_handoff_handles(&headers).is_err());
        }
    }
}
