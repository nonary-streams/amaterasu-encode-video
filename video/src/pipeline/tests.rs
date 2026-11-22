use super::*;
use crate::model::{AmdAv1LatencyMode, EncoderSelection};
use crate::plane::{CaptureArrival, FrameMetadata, GeometryProgress, OwnedFrame, Progress};
use amaterasu_media::{CaptureGeometry, DesktopRect};
use amaterasu_module_sdk::EncoderIdentity;
const CAPTURE: &str = "amaterasu.capture-dxgi/1";

mod capture_preflight_retry;
mod managed_capture;
mod preflight_sdk;
mod request_retirement;
mod stream_issues;

#[test]
fn stage_timing_counters_distinguish_frame_arrival_encode_copy_poll_and_admission() {
    let mut timings = StageTimings::default();
    let accepted = Progress {
        submitted: true,
        owned_frame: Some(OwnedFrame {
            width: 16,
            height: 16,
            format: 1,
            stride: 64,
            bytes: vec![0; 16],
        }),
        capture_callback_us: 140,
        capture_callback_count: 1,
        capture_frame_count: 1,
        encoder_submit_us: 12,
        frame_copy_us: 31,
        gpu_processor_us: Some(45),
        encoder_poll_us: 7,
        transport_admission_us: 4,
        transport_admission_count: 1,
        ..Progress::default()
    };
    timings.record(&accepted);
    let pending = Progress {
        encoder_poll_us: 2,
        ..Progress::default()
    };
    timings.record(&pending);

    assert_eq!(timings.capture_callback.total_us, 140);
    assert_eq!(timings.captured_frames, 1);
    assert_eq!(timings.encoder_submit.total_us, 12);
    assert_eq!(timings.frame_copy.total_us, 31);
    assert_eq!(timings.gpu_processor.calls, 1);
    assert_eq!(timings.gpu_processor.total_us, 45);
    assert_eq!(timings.encoder_poll.calls, 2);
    assert_eq!(timings.encoder_poll.total_us, 9);
    assert_eq!(timings.transport_admission.total_us, 4);
}

#[test]
fn diagnostic_windows_are_bounded_and_reset_stage_maxima_and_counts() {
    let start = Instant::now();
    let mut window = DiagnosticWindow::new(start);
    window.record(&Progress {
        submitted: true,
        capture_callback_count: 1,
        capture_frame_count: 1,
        capture_callback_us: 900,
        encoder_submit_us: 300,
        ..Progress::default()
    });
    assert!(window.take_if_due(start + Duration::from_secs(9)).is_none());
    let first = window.take_if_due(start + Duration::from_secs(10)).unwrap();
    assert_eq!(first.submitted, 1);
    assert_eq!(first.timings.capture_callback.max_us, 900);
    assert_eq!(first.timings.encoder_submit.total_us, 300);
    window.record(&Progress {
        dropped: true,
        capture_callback_count: 1,
        capture_callback_us: 20,
        ..Progress::default()
    });
    let second = window.take_if_due(start + Duration::from_secs(20)).unwrap();
    assert_eq!(second.submitted, 0);
    assert_eq!(second.dropped, 1);
    assert_eq!(second.timings.capture_callback.max_us, 20);
    assert_eq!(second.timings.capture_callback.calls, 1);
}

#[derive(Default)]
struct Runtime {
    next: u64,
    operations: BTreeMap<String, u64>,
    failed_encoder_operations: std::collections::BTreeSet<String>,
    ended: std::collections::BTreeSet<u64>,
    cancel_failures: usize,
    release_failures: usize,
    parent_failures: usize,
    open_effects: usize,
    pending: BTreeMap<u64, Value>,
    commands: Vec<Command>,
    completed: Vec<(u64, Value)>,
    cancelled: bool,
    lost_complete: bool,
    fail_encoder_cleanup: bool,
    lose_accept: bool,
    lose_result: bool,
    omit_reference_metadata: bool,
    capture_geometry: Option<Value>,
    capture_touch_surface: Option<Value>,
    capture_source_observation: Option<Value>,
    bound_capture_open_identity: Option<(u64, String)>,
    bound_capture_lookup_identity: Option<(u64, String)>,
    capture_open_errors: BTreeMap<CaptureProvider, &'static str>,
    constant_rate_offers: std::collections::BTreeSet<CaptureProvider>,
    capture_admission_errors: BTreeMap<CaptureProvider, &'static str>,
    capture_outputs: BTreeMap<CaptureProvider, Vec<Value>>,
    capture_page_size: Option<usize>,
    capture_outputs_after_first_page: Option<Vec<Value>>,
    capture_enumeration_override: Option<Value>,
    omit_capture_contract: bool,
    omit_encoder_contract: bool,
    encoder_open_error: Option<&'static str>,
    encoder_open_error_once: Option<&'static str>,
    encoder_close_error_once: Option<&'static str>,
    encoder_enumeration_override: Option<Value>,
    encoder_probe_replies: BTreeMap<String, Value>,
    lose_probe_accept: bool,
    hold_encoder_probes: bool,
    hold_encoder_enumeration: bool,
}

impl Runtime {
    fn send(&mut self, command: Command) -> amaterasu_module_sdk::ModuleResult<Response> {
        self.commands.push(command.clone());
        Ok(match command {
            Command::CheckRequest { .. } => {
                if self.cancelled {
                    Response::error("cancelled", "")
                } else {
                    Response::Ok
                }
            }
            Command::LookupRequest { operation_id, .. } => match self.operations.get(&operation_id)
            {
                Some(id) => Response::Accepted { id: *id },
                None => Response::error("not_found", "operation missing"),
            },
            Command::Request {
                service,
                payload,
                operation_id,
                parent,
                ..
            } => {
                if let Some(id) = self.operations.get(&operation_id) {
                    return Ok(Response::Accepted { id: *id });
                }
                if parent.is_some_and(|parent| self.ended.contains(&parent)) {
                    return Ok(Response::error("permission_denied", "parent ended"));
                }
                let action = payload["action"].as_str().unwrap();
                let capture_provider = capture_provider_for_service(&service);
                if action == "open"
                    && let Some(provider) = capture_provider
                    && let Some(code) = self.capture_admission_errors.get(&provider)
                {
                    return Ok(Response::error(code, ""));
                }
                self.next += 1;
                self.operations.insert(operation_id.clone(), self.next);
                if action == "open" {
                    self.open_effects += 1;
                }
                let result = if (service == ENCODE || service == "example.encode/1")
                    && action == "close"
                    && let Some(code) = self.encoder_close_error_once.take()
                {
                    error(code)
                } else if self.fail_encoder_cleanup
                    && (service == ENCODE || service == "example.encode/1")
                    && matches!(action, "lookup" | "close")
                {
                    error("hardware_error")
                } else if (service == ENCODE || service == "example.encode/1")
                    && action == "enumerate"
                {
                    self.encoder_enumeration_override
                        .clone()
                        .unwrap_or_else(|| {
                            json!({
                                "ok":true,"enabled":true,"encoders":[{
                                    "identity":encoder_identity(),"name":"Test NVIDIA H.264",
                                    "codec":"h264","hardware":true,"vendor_id":0x10de
                                }]
                            })
                        })
                } else if (service == ENCODE || service == "example.encode/1") && action == "probe"
                {
                    self.encoder_probe_replies
                        .get(payload["encoder"]["clsid"].as_str().unwrap())
                        .cloned()
                        .unwrap_or_else(|| {
                            probe_reply(&payload["encoder"], &payload["configuration"], true)
                        })
                } else if (service == ENCODE || service == "example.encode/1")
                    && action == "open"
                    && self.encoder_open_error.is_some()
                {
                    error(self.encoder_open_error.unwrap())
                } else if let Some(provider) = capture_provider {
                    if action == "enumerate" {
                        if let Some(reply) = &self.capture_enumeration_override {
                            reply.clone()
                        } else {
                            let changed_page = payload.get("offset").is_some()
                                && self.capture_outputs_after_first_page.is_some();
                            let outputs = if changed_page {
                                self.capture_outputs_after_first_page.clone().unwrap()
                            } else {
                                self.capture_outputs
                                    .get(&provider)
                                    .cloned()
                                    .unwrap_or_default()
                            };
                            if let Some(page_size) = self.capture_page_size {
                                let offset =
                                    payload.get("offset").and_then(Value::as_u64).unwrap_or(0)
                                        as usize;
                                let end = offset.saturating_add(page_size).min(outputs.len());
                                let mut reply = json!({"ok":true,"outputs":outputs[offset..end]});
                                reply["enumeration_id"] = json!(if changed_page {
                                    "b".repeat(64)
                                } else {
                                    "a".repeat(64)
                                });
                                if end < outputs.len() {
                                    reply["next_offset"] = json!(end);
                                }
                                reply
                            } else {
                                json!({"ok":true,"outputs":outputs})
                            }
                        }
                    } else if action == "open" {
                        if let Some(code) = self.capture_open_errors.get(&provider) {
                            error(code)
                        } else {
                            let mut result = json!({"ok":true,"stream":41});
                            if payload.get("capture_binding").is_some() {
                                let (handle, operation) =
                                    self.bound_capture_open_identity.clone().unwrap_or_else(|| {
                                        (41, payload["operation_id"].as_str().unwrap().into())
                                    });
                                result["stream"] = json!(handle);
                                result["operation_id"] = json!(operation);
                            }
                            if payload["constant_rate"] == true
                                && (provider == CaptureProvider::Wgc
                                    || self.constant_rate_offers.contains(&provider))
                            {
                                result["constant_rate"] = json!(true);
                            }
                            if let Some(clock) = payload.get("resource_capture_clock") {
                                result["resource_capture_clock"] = clock.clone();
                                if !self.omit_capture_contract {
                                    result["resource_callback_contract"] =
                                        json!("cross_service_safe");
                                }
                            }
                            if let Some(geometry) = &self.capture_geometry {
                                result["desktop_geometry"] = geometry.clone();
                            }
                            if let Some(touch_surface) = &self.capture_touch_surface {
                                result["touch_surface"] = touch_surface.clone();
                            }
                            if let Some(observed) = &self.capture_source_observation {
                                result["observed_capture"] = observed.clone();
                            }
                            result
                        }
                    } else if action == "lookup"
                        && let Some(observed) = &self.capture_source_observation
                    {
                        let (handle, operation) = self
                            .bound_capture_lookup_identity
                            .clone()
                            .unwrap_or_else(|| {
                                (41, payload["operation_id"].as_str().unwrap().into())
                            });
                        json!({"ok":true,"stream":handle,"operation_id":operation,
                            "observed_capture":observed})
                    } else if action == "select_source" {
                        json!({
                            "ok":true,"selection_state":"ready",
                            "output":{"id":"portal-test-output","source_type":"monitor","width":1920,"height":1080,
                                "format":"bgra8","pipewire_node":77,"geometry_supported":false}
                        })
                    } else {
                        json!({"ok":true,"stream":41})
                    }
                } else if (service == ENCODE || service == "example.encode/1") && action == "open" {
                    if let Some(code) = self
                        .encoder_open_error_once
                        .take()
                        .or(self.encoder_open_error)
                    {
                        self.failed_encoder_operations.insert(operation_id);
                        error(code)
                    } else {
                        let mut result = json!({"ok":true,"session_id":51,"packet_boundaries":payload["packet_boundaries"]});
                        if payload.get("resource_output_clock").is_some() {
                            result["resource_output_clock"] =
                                payload["resource_output_clock"].clone();
                            result["resource_sequence_policy"] = json!("strict_source_echo");
                            if !self.omit_encoder_contract {
                                result["resource_callback_contract"] = json!("cross_service_safe");
                            }
                        }
                        result["codec"] = payload["configuration"]
                            .get("codec")
                            .and_then(Value::as_str)
                            .unwrap_or("h264")
                            .into();
                        if payload["configuration"]["extension_profile"].is_object() {
                            result["extension_profile"] =
                                payload["configuration"]["extension_profile"].clone();
                        }
                        if !self.omit_reference_metadata {
                            result["max_reference_frames"] =
                                payload["configuration"]["max_reference_frames"].clone();
                        }
                        result
                    }
                } else if (service == ENCODE || service == "example.encode/1")
                    && action == "lookup"
                    && payload
                        .get("operation_id")
                        .and_then(Value::as_str)
                        .is_some_and(|operation| self.failed_encoder_operations.contains(operation))
                {
                    error("not_found")
                } else {
                    let mut result = json!({"ok":true,"session_id":51,"packet_boundaries":payload["packet_boundaries"]});
                    result["codec"] = payload["configuration"]
                        .get("codec")
                        .and_then(Value::as_str)
                        .unwrap_or("h264")
                        .into();
                    if payload["configuration"]["extension_profile"].is_object() {
                        result["extension_profile"] =
                            payload["configuration"]["extension_profile"].clone();
                    }
                    if !self.omit_reference_metadata {
                        result["max_reference_frames"] =
                            payload["configuration"]["max_reference_frames"].clone();
                    }
                    result
                };
                self.pending.insert(self.next, result);
                if std::mem::take(&mut self.lose_accept)
                    || action == "probe" && std::mem::take(&mut self.lose_probe_accept)
                {
                    return Err("lost accepted reply".into());
                }
                Response::Accepted { id: self.next }
            }
            Command::TakeResult { request } => {
                if self.hold_encoder_probes
                    && self.commands.iter().any(|command| {
                        matches!(command, Command::Request { service, operation_id, payload, .. }
                        if (service == ENCODE || service == "example.encode/1") && payload["action"] == "probe"
                        && self.operations.get(operation_id) == Some(&request))
                    })
                {
                    return Ok(Response::Pending);
                }
                if self.hold_encoder_enumeration
                    && self.commands.iter().any(|command| {
                        matches!(command, Command::Request { service, operation_id, payload, .. }
                        if (service == ENCODE || service == "example.encode/1") && payload["action"] == "enumerate"
                        && self.operations.get(operation_id) == Some(&request))
                    })
                {
                    return Ok(Response::Pending);
                }
                if std::mem::take(&mut self.lose_result) {
                    return Err("lost result reply".into());
                }
                Response::Result {
                    payload: self
                        .pending
                        .get(&request)
                        .cloned()
                        .unwrap_or(json!({"ok":false,"code":"not_found"})),
                }
            }
            Command::Cancel { .. } if self.cancel_failures > 0 => {
                self.cancel_failures -= 1;
                return Err("cancel lost".into());
            }
            Command::ReleaseResult { .. } if self.release_failures > 0 => {
                self.release_failures -= 1;
                return Err("release lost".into());
            }
            Command::ReleaseResult { request } => {
                self.pending.remove(&request);
                Response::Ok
            }
            Command::Complete { request, payload } => {
                if self.parent_failures > 0 {
                    self.parent_failures -= 1;
                    return Err("parent completion lost".into());
                }
                self.ended.insert(request);
                self.completed.push((request, payload));
                if self.lost_complete {
                    Response::error("request_ended", "")
                } else {
                    Response::Ok
                }
            }
            _ => Response::Ok,
        })
    }
}

fn capture_provider_for_service(service: &str) -> Option<CaptureProvider> {
    if service == "acme.capture/1" || service == "other.capture/1" {
        let id = if service == "acme.capture/1" {
            "acme"
        } else {
            "other"
        };
        return serde_json::from_value(json!(id)).ok();
    }
    [
        CaptureProvider::Dxgi,
        CaptureProvider::Wgc,
        CaptureProvider::Pipewire,
        CaptureProvider::Vkms,
        CaptureProvider::X11,
        CaptureProvider::Kms,
    ]
    .into_iter()
    .find(|provider| provider.service() == service)
}

#[derive(Default)]
struct FakePlane {
    source_format_open: bool,
    source_response_mutation: Option<&'static str>,
    source_preflight_statuses: VecDeque<amaterasu_module_sdk::abi::Status>,
    source_preflight_delay: Duration,
    source_queries: Vec<(
        CaptureProvider,
        amaterasu_module_sdk::capture::SourcePreflightRequest,
    )>,
    same_pump_output: Option<Arc<Mutex<Queues>>>,
    selected_encoders: Vec<String>,
    gpu_configurations: Vec<(u64, Option<serde_json::Value>)>,
    gpu_configuration_failure: bool,
    gpu_updates: Vec<(u64, Value)>,
    gpu_update_failure: bool,
    gpu_update_internal: bool,
    source_starts: Vec<(u64, u64, u64)>,
    source_pumps: Vec<(u64, bool)>,
    source_drains: usize,
    calls: usize,
    pump_delay: Duration,
    drains: usize,
    inputs: Vec<(CaptureProvider, bool, bool, bool, bool, u64, u64)>,
    dropped: bool,
    fail: bool,
    failure_code: Option<&'static str>,
    failure_code_once: Option<&'static str>,
    frame_failure: Option<(LifecycleLayer, NativeStreamFailure)>,
    hdr_failure: Option<&'static str>,
    freshness_api: bool,
    capture_timestamp_api: bool,
    capture_pacing_timestamp_us: u64,
    capture_observed_at: Option<Instant>,
    capture_reused: bool,
    geometry_checks: Vec<Option<CaptureGeometry>>,
    geometry_results: VecDeque<Result<GeometryProgress, &'static str>>,
    /// Native geometry reported for owned KWin outputs.
    owned_geometry: Option<CaptureGeometry>,
    /// Both native tables carry the DMA-BUF tails for the vkms provider.
    dmabuf_ready: bool,
    /// The next DMA-BUF capture reports that this stream cannot use GPU frames.
    dmabuf_fallback_once: Option<&'static str>,
    frame_paths: Vec<crate::plane::FramePath>,
    /// The vkms table carries the capture v1.5 presentation query.
    presentation_api: bool,
    presentation_failure: Option<PresentationFailure>,
    /// Newest completed presentation; sequence zero means none yet.
    presentation: amaterasu_media::PresentationStatus,
    presentation_queries: usize,
    event_api: bool,
    notices: VecDeque<amaterasu_module_sdk::capture::CaptureNotice>,
    swap_decisions: Vec<(u64, u64, amaterasu_module_sdk::capture::SwapDecision)>,
    swap_reply_error: bool,
    retired_events: Vec<u64>,
    finished_streams: Vec<u64>,
}

impl Plane for FakePlane {
    fn take_frame_failure(&mut self, _: u64) -> Option<(LifecycleLayer, NativeStreamFailure)> {
        self.frame_failure.take()
    }

    fn hdr_metadata(
        &mut self,
        _: u64,
        _: CaptureProvider,
        _: u64,
    ) -> Result<Option<amaterasu_media::HdrMetadata>, &'static str> {
        self.hdr_failure.map_or(Ok(None), Err)
    }

    fn source_preflight(
        &mut self,
        provider: CaptureProvider,
        request: &amaterasu_module_sdk::capture::SourcePreflightRequest,
    ) -> Result<
        amaterasu_module_sdk::capture::SourcePreflightResponse,
        amaterasu_module_sdk::abi::Status,
    > {
        use amaterasu_module_sdk::capture::{SourceModeCapabilities, SourcePreflightResponse};
        self.source_queries.push((provider, request.clone()));
        if !self.source_preflight_delay.is_zero() {
            std::thread::sleep(self.source_preflight_delay);
        }
        if let Some(status) = self.source_preflight_statuses.pop_front() {
            return Err(status);
        }
        let mut response = SourcePreflightResponse::ready(
            request,
            vec![SourceModeCapabilities {
                source_class: request.source_class,
                min_width: 1,
                max_width: 8192,
                min_height: 1,
                max_height: 8192,
                min_refresh_millihz: 1000,
                max_refresh_millihz: 1_000_000,
                sdr: true,
                hdr: true,
                bit_depths: vec![8, 10],
                format_open: self.source_format_open,
            }],
        );
        match self.source_response_mutation {
            Some("echo") => response.request.route = Some("another-output".into()),
            Some("legacy") => {
                response.capabilities[0].bit_depths.clear();
                response.capabilities[0].format_open = false;
            }
            Some("unavailable") => {
                response = SourcePreflightResponse::unavailable(request, "source_not_ready")
            }
            Some("unsupported") => return Err(amaterasu_media::MEDIA_UNSUPPORTED),
            _ => {}
        }
        Ok(response)
    }
    fn update_gpu(&mut self, stream: u64, settings: &Value) -> Result<(), &'static str> {
        self.gpu_updates.push((stream, settings.clone()));
        if self.gpu_update_internal {
            Err("gpu_processor_update_internal")
        } else if self.gpu_update_failure {
            Err("rejected")
        } else {
            Ok(())
        }
    }
    fn configure_gpu(
        &mut self,
        stream: u64,
        selection: Option<&crate::model::GpuProcessing>,
    ) -> Result<(), &'static str> {
        self.gpu_configurations.push((
            stream,
            selection.map(|value| serde_json::to_value(value).unwrap()),
        ));
        if self.gpu_configuration_failure {
            Err("gpu_processor_settings_rejected")
        } else {
            Ok(())
        }
    }
    fn select_encoder(&mut self, service: &str) {
        self.selected_encoders.push(service.to_owned());
    }
    fn start_source(
        &mut self,
        video: u64,
        session: u64,
        source: u64,
        _: &Configuration,
        _: u64,
        _: [u8; 16],
    ) -> Result<(), &'static str> {
        self.source_starts.push((video, session, source));
        Ok(())
    }
    fn start_submitted(
        &mut self,
        video: u64,
        session: u64,
        source: u64,
        _: &Configuration,
        _: u64,
        _: [u8; 16],
    ) -> Result<(), &'static str> {
        self.source_starts.push((video, session, source));
        Ok(())
    }
    fn pump_source(&mut self, video: u64, _: u64, idr: bool) -> Result<bool, &'static str> {
        self.source_pumps.push((video, idr));
        Ok(true)
    }
    fn drain_source(&mut self, _: u64) -> Result<bool, &'static str> {
        self.source_drains += 1;
        Ok(true)
    }
    fn capture_notice(
        &mut self,
        _: u64,
        _: CaptureProvider,
        _: u64,
    ) -> Result<Option<amaterasu_module_sdk::capture::CaptureNotice>, &'static str> {
        Ok(self
            .event_api
            .then(|| self.notices.pop_front().unwrap_or_default()))
    }
    fn resolve_capture_swap(
        &mut self,
        video: u64,
        id: u64,
        decision: amaterasu_module_sdk::capture::SwapDecision,
    ) -> Result<(), &'static str> {
        if self.swap_reply_error {
            return Err("capture_swap_reply_failed");
        }
        self.swap_decisions.push((video, id, decision));
        Ok(())
    }
    fn release_stream(&mut self, video: u64) {
        self.retired_events.push(video);
    }
    fn finish_stream(&mut self, video: u64) {
        self.finished_streams.push(video);
    }
    fn verify_geometry(
        &mut self,
        _: CaptureProvider,
        _: u64,
        expected: Option<CaptureGeometry>,
    ) -> Result<GeometryProgress, &'static str> {
        self.geometry_checks.push(expected);
        self.geometry_results
            .pop_front()
            .unwrap_or(Ok(GeometryProgress::Ready))
    }

    fn geometry(
        &mut self,
        _: CaptureProvider,
        _: u64,
    ) -> Result<Option<CaptureGeometry>, &'static str> {
        Ok(self.owned_geometry)
    }

    fn dmabuf_unavailable(&self, _: u64, _: CaptureProvider) -> Option<&'static str> {
        (!self.dmabuf_ready).then_some("capture_dmabuf_interface_unavailable")
    }

    fn latest_presentation(
        &mut self,
        _: CaptureProvider,
        _: u64,
    ) -> Result<crate::plane::PresentationQuery, PresentationFailure> {
        use crate::plane::PresentationQuery;
        self.presentation_queries += 1;
        if let Some(failure) = self.presentation_failure.take() {
            return Err(failure);
        }
        Ok(if !self.presentation_api {
            PresentationQuery::Unavailable
        } else if self.presentation.sequence == 0 {
            PresentationQuery::Pending
        } else {
            PresentationQuery::Latest(self.presentation)
        })
    }

    fn pump(&mut self, input: Pump<'_>) -> Result<Progress, &'static str> {
        if !self.pump_delay.is_zero() {
            std::thread::sleep(self.pump_delay);
        }
        self.calls += 1;
        self.inputs.push((
            input.provider,
            input.capture_due,
            input.force_idr,
            input.repeat_due,
            input.repeat_frame.is_some(),
            input.sequence,
            input.timestamp_us,
        ));
        self.frame_paths.push(input.frame_path);
        let gpu = input.frame_path == FramePath::DmaBuf
            || (input.frame_path == FramePath::Generic
                && input.configuration.extension_profile.is_some());
        if gpu
            && input.capture_due
            && let Some(reason) = self.dmabuf_fallback_once.take()
        {
            return Ok(Progress {
                dmabuf_fallback: Some(reason),
                ..Progress::default()
            });
        }
        if let Some(code) = self.failure_code_once.take() {
            Err(code)
        } else if let Some(code) = self.failure_code {
            Err(code)
        } else if self.fail {
            Err("frame_rejected")
        } else {
            let capture_reused = input.capture_due && input.constant_rate && self.capture_reused;
            let fresh_capture = input.capture_due && !capture_reused;
            let capture_submitted = input.capture_due && !self.dropped;
            let repeat_attempted = !capture_submitted
                && !self.dropped
                && input.repeat_due
                && (input.repeat_frame.is_some() || gpu);
            if (capture_submitted || repeat_attempted)
                && let Some(queues) = &self.same_pump_output
            {
                let bytes = [1_u8];
                let packet = amaterasu_media::EncodedPacket {
                    codec: amaterasu_media::CODEC_H264,
                    flags: 0,
                    data: bytes.as_ptr(),
                    len: bytes.len(),
                    timestamp_us: input.timestamp_us,
                    sequence: input.sequence,
                };
                // SAFETY: the live bytes are copied synchronously by the queue.
                assert_eq!(
                    unsafe { queues.lock().unwrap().push(input.video, &packet) },
                    amaterasu_module_sdk::abi::STATUS_OK
                );
            }
            Ok(Progress {
                dropped: self.dropped,
                submitted: capture_submitted || repeat_attempted,
                repeat_attempted,
                capture_reused,
                capture_arrival: (fresh_capture
                    && input.provider == CaptureProvider::Wgc
                    && (!input.constant_rate || self.freshness_api || self.capture_timestamp_api))
                    .then(|| CaptureArrival {
                        timestamp_us: if self.capture_timestamp_api {
                            self.capture_pacing_timestamp_us
                        } else {
                            input.sequence.saturating_mul(16_667).max(1)
                        },
                        observed_at: self.capture_observed_at.unwrap_or_else(Instant::now),
                    }),
                frame: capture_submitted.then_some(FrameMetadata {
                    width: input.configuration.width,
                    height: input.configuration.height,
                    stride: input.configuration.width * 4,
                    timestamp_us: input.timestamp_us,
                    sequence: input.sequence,
                }),
                dmabuf_fresh: (gpu && (input.capture_due || repeat_attempted))
                    .then_some(input.capture_due),
                dmabuf_presentation: (gpu
                    && (input.capture_due || repeat_attempted)
                    && self.presentation.sequence != 0)
                    .then_some(self.presentation.sequence),
                owned_frame: (capture_submitted && !gpu).then_some(OwnedFrame {
                    width: input.configuration.width,
                    height: input.configuration.height,
                    format: amaterasu_media::PIXEL_BGRA8,
                    stride: input.configuration.width * 4,
                    bytes: vec![
                        0;
                        input.configuration.width as usize
                            * input.configuration.height as usize
                            * 4
                    ],
                }),
                ..Progress::default()
            })
        }
    }
    fn drain(&mut self, _: u64) -> Result<bool, &'static str> {
        self.drains += 1;
        if self.fail {
            Err("encoder_drain_failed")
        } else {
            Ok(true)
        }
    }
}

fn geometry() -> CaptureGeometry {
    CaptureGeometry::new(
        DesktopRect::new(-1920, 0, 1920, 1080).unwrap(),
        DesktopRect::new(-1920, -200, 3840, 1440).unwrap(),
    )
    .unwrap()
}

fn encoder_identity() -> EncoderIdentity {
    EncoderIdentity {
        clsid: "{00000000-0000-0000-0000-000000000001}".into(),
        hardware_url: Some("test://encoder/nvidia".into()),
        friendly_name: "Test NVIDIA H.264".into(),
    }
}

fn probe_reply(identity: &Value, configuration: &Value, usable: bool) -> Value {
    json!({"ok":true,"codec":configuration.get("codec").and_then(Value::as_str).unwrap_or("h264"),"encoder":identity,"configuration":configuration,
        "usable":usable,"settled":true,
        "code":if usable { None } else { Some("encoder_unusable") },
        "reason":if usable { None } else { Some("encoder_open_failed") }})
}

fn auto_open() -> Operation {
    let mut operation = open();
    let Operation::Open { encoder, .. } = &mut operation else {
        unreachable!()
    };
    *encoder = EncoderSelection::Backend(EncoderBackend::Auto);
    operation
}

fn candidate_description(clsid: &str, hardware: bool) -> Value {
    json!({"identity":{"clsid":clsid,"hardware_url":null,"friendly_name":"H.264"},
        "name":"H.264","codec":"h264","hardware":hardware,"vendor_id":null})
}
fn setup() -> (Pipeline, Runtime, FakePlane) {
    setup_with_providers([CaptureProvider::Dxgi].into())
}

fn setup_with_providers(
    capture_providers: BTreeSet<CaptureProvider>,
) -> (Pipeline, Runtime, FakePlane) {
    (
        Pipeline::new(
            Settings {
                enabled: true,
                capture_providers,
                ..Settings::default()
            },
            "test".into(),
            Arc::new(Mutex::new(Queues::default())),
        ),
        Runtime::default(),
        FakePlane::default(),
    )
}

fn canonical_open(capture_mode: &str, provider: CaptureProvider, output: &str) -> Operation {
    serde_json::from_value(json!({
        "action":"open",
        "capture":capture_mode,
        "capture_provider":provider,
        "output":output,
        "encoder":{
            "clsid":"{00000000-0000-0000-0000-000000000001}",
            "friendly_name":"Test NVIDIA H.264",
            "hardware_url":"test://encoder/nvidia"
        },
        "configuration":{
            "width":1920,
            "height":1080,
            "fps":60,
            "bitrate":5000000
        }
    }))
    .unwrap()
}

fn capture_output(id: &str, device_name: &str) -> Value {
    json!({
        "id": id,
        "device_name": device_name,
        "attached": true,
        "left": 0,
        "top": 0,
        "width": 1920,
        "height": 1080,
        "rotation": 1,
        "adapter_vendor_id": 0x10de,
        "adapter_device_id": 0x1234
    })
}

fn x11_output(id: &str, device_name: &str, width: u32, height: u32) -> Value {
    json!({
        "id": id,
        "adapter": "x11",
        "adapter_vendor_id": null,
        "adapter_device_id": null,
        "adapter_description": null,
        "device_name": device_name,
        "attached": true,
        "left": 0,
        "top": 0,
        "width": width,
        "height": height,
        "rotation": 1
    })
}

fn kms_output(id: &str, card: &str, width: u32, height: u32) -> Value {
    json!({
        "id": id,
        "adapter": format!("/dev/dri/{card}"),
        "adapter_vendor_id": null,
        "adapter_device_id": null,
        "adapter_description": "DRM/KMS primary plane",
        "device_name": format!("HDMI-A-1 ({card})"),
        "attached": true,
        "framebuffer_export_supported": true,
        "readback_reason": null,
        "left": 0,
        "top": 0,
        "width": width,
        "height": height,
        "rotation": 1
    })
}

fn open() -> Operation {
    Operation::Open {
        packet_boundaries: false,
        operation_id: None,
        capture_provider: CaptureProvider::Dxgi,
        auto_capture: false,
        constant_rate: false,
        wgc_pacing_smoothing: true,
        minimum_fps_target: 20.0,
        output: "display-1".into(),
        encoder: EncoderSelection::Identity(encoder_identity()),
        encoder_provider: None,
        configuration: Box::new(Configuration {
            gpu_processing: None,
            extension_profile: None,
            video_stream_format: amaterasu_module_sdk::VideoStreamFormat::H264_SDR,
            slices_per_frame: 1,
            qp: 28,
            min_threads: 2,
            width: 1920,
            height: 1080,
            fps: 60,
            fps_milli: None,
            bitrate: 5_000_000,
            codec: amaterasu_media::VideoCodec::H264,
            color_mode: amaterasu_media::ColorMode::default(),
            max_reference_frames: 0,
            nvenc_settings: amaterasu_module_sdk::NvencSettings::default(),
            nvenc_spatial_aq: false,
            amd_av1_latency_mode: AmdAv1LatencyMode::Auto,
            sw_preset: None,
            sw_tune: None,
        }),
    }
}

fn open_configuration() -> Configuration {
    let Operation::Open { configuration, .. } = open() else {
        unreachable!()
    };
    *configuration
}

#[test]
fn software_options_reach_encoder_open_and_stream_status_unchanged() {
    let (mut pipeline, mut runtime, mut plane) = setup();
    let mut operation = open();
    let Operation::Open {
        configuration,
        encoder,
        ..
    } = &mut operation
    else {
        unreachable!()
    };
    configuration.sw_preset = Some("ultrafast".into());
    configuration.sw_tune = Some("grain,zerolatency".into());
    *encoder = amaterasu_module_sdk::EncoderSelection::Identity(EncoderIdentity {
        clsid: "amaterasu.software.x264".into(),
        hardware_url: None,
        friendly_name: "x264 software H.264".into(),
    });
    pipeline.handle("alice", 99, operation, &mut |command| runtime.send(command));
    tick(&mut pipeline, &mut runtime, &mut plane, 4);
    assert_eq!(pipeline.streams[&1].stage as u8, Stage::Running as u8);
    assert!(runtime.commands.iter().any(|command| matches!(command,
        Command::Request { service, payload, .. } if service == ENCODE
            && payload["encoder"]["clsid"] == "amaterasu.software.x264"
            && payload["configuration"]["sw_preset"] == "ultrafast"
            && payload["configuration"]["sw_tune"] == "grain,zerolatency"
    )));
    assert_eq!(
        runtime.completed[0].1["configuration"]["sw_preset"],
        "ultrafast"
    );
    assert_eq!(
        runtime.completed[0].1["configuration"]["sw_tune"],
        "grain,zerolatency"
    );
}

#[test]
fn required_reference_frame_limit_is_forwarded_and_confirmed() {
    let (mut pipeline, mut runtime, mut plane) = setup();
    let mut operation = open();
    let Operation::Open { configuration, .. } = &mut operation else {
        unreachable!();
    };
    configuration.max_reference_frames = 3;
    pipeline.handle("alice", 99, operation, &mut |command| runtime.send(command));
    tick(&mut pipeline, &mut runtime, &mut plane, 4);
    assert_eq!(pipeline.streams[&1].stage as u8, Stage::Running as u8);
    assert!(runtime.commands.iter().any(|command| matches!(
        command,
        Command::Request { service, payload, .. }
            if service == ENCODE
                && payload["configuration"]["max_reference_frames"] == 3
    )));
    assert_eq!(
        runtime.completed[0].1["configuration"]["max_reference_frames"],
        3
    );
}

#[test]
fn selected_color_mode_is_forwarded_to_encoder_open() {
    let (mut pipeline, mut runtime, mut plane) = setup();
    let mut operation = open();
    let Operation::Open { configuration, .. } = &mut operation else {
        unreachable!();
    };
    configuration.color_mode = amaterasu_media::ColorMode::Bt601Limited;
    pipeline.handle("alice", 99, operation, &mut |command| runtime.send(command));
    tick(&mut pipeline, &mut runtime, &mut plane, 8);

    let encoder_open = runtime
        .commands
        .iter()
        .find_map(|command| match command {
            Command::Request {
                service, payload, ..
            } if service == ENCODE && payload["action"] == "open" => Some(payload),
            _ => None,
        })
        .unwrap();
    assert_eq!(encoder_open["configuration"]["color_mode"], "bt601_limited");
}

#[test]
fn constant_rate_delivery_requires_the_selected_capture_provider_to_confirm_it() {
    let (mut pipeline, mut runtime, mut plane) = setup();
    let mut request = open();
    let Operation::Open {
        capture_provider,
        constant_rate,
        ..
    } = &mut request
    else {
        unreachable!();
    };
    *capture_provider = CaptureProvider::Wgc;
    *constant_rate = true;
    pipeline.providers.insert(CaptureProvider::Wgc);

    pipeline.handle("alice", 99, request, &mut |command| runtime.send(command));
    tick(&mut pipeline, &mut runtime, &mut plane, 4);

    assert_eq!(runtime.completed[0].1["constant_rate"], true);
    assert_eq!(runtime.completed[0].1["wgc_pacing_smoothing"], true);
    assert!(runtime.commands.iter().any(|command| matches!(
        command,
        Command::Request { service, payload, .. }
            if service == "amaterasu.capture-wgc/1"
                && payload["action"] == "open"
                && payload["constant_rate"] == true
                && payload.get("wgc_pacing_smoothing").is_none()
    )));

    let (mut pipeline, mut runtime, mut plane) = setup();
    let mut request = open();
    let Operation::Open { constant_rate, .. } = &mut request else {
        unreachable!();
    };
    *constant_rate = true;
    pipeline.handle("alice", 100, request, &mut |command| runtime.send(command));
    tick(&mut pipeline, &mut runtime, &mut plane, 16);
    assert_eq!(
        runtime.completed[0].1["code"],
        "capture_constant_rate_unconfirmed"
    );
    assert_eq!(runtime.open_effects, 1);
    assert!(runtime.commands.iter().any(|command| matches!(
        command,
        Command::Request { service, payload, .. }
            if service == CaptureProvider::Dxgi.service() && payload["action"] == "close"
    )));

    let mut request = open();
    let Operation::Open {
        capture_provider,
        constant_rate,
        ..
    } = &mut request
    else {
        unreachable!();
    };
    *capture_provider = capture_provider_for_service("acme.capture/1").unwrap();
    *constant_rate = true;
    let settings: Settings = serde_json::from_value(json!({
        "enabled":true,
        "capture_providers":[],
        "external_capture_providers":{"acme":"acme.capture/1"}
    }))
    .unwrap();
    settings.validate().unwrap();
    let mut pipeline = Pipeline::new(
        settings,
        "test".into(),
        Arc::new(Mutex::new(Queues::default())),
    );
    let mut runtime = Runtime::default();
    runtime.constant_rate_offers.insert(*capture_provider);
    let mut plane = FakePlane::default();
    pipeline.handle("alice", 101, request, &mut |command| runtime.send(command));
    tick(&mut pipeline, &mut runtime, &mut plane, 8);
    assert_eq!(runtime.completed[0].1["constant_rate"], true);
}

#[test]
fn wgc_pacing_tracks_capture_arrival_independently_of_encoder_backpressure() {
    let (mut pipeline, mut runtime, mut plane) = setup();
    let mut request = open();
    let Operation::Open {
        capture_provider,
        configuration,
        ..
    } = &mut request
    else {
        unreachable!();
    };
    *capture_provider = CaptureProvider::Wgc;
    configuration.width = 16;
    configuration.height = 16;
    configuration.fps = 60;
    configuration.bitrate = 100_000;
    pipeline.providers.insert(CaptureProvider::Wgc);
    pipeline.handle("alice", 99, request, &mut |command| runtime.send(command));
    tick(&mut pipeline, &mut runtime, &mut plane, 5);

    assert_eq!(pipeline.streams[&1].wgc_pacing.group_frames, 1);
    let submitted = pipeline.streams[&1].submitted;
    plane.dropped = true;
    pipeline.streams.get_mut(&1).unwrap().next_frame = Instant::now();
    tick(&mut pipeline, &mut runtime, &mut plane, 1);

    let stream = &pipeline.streams[&1];
    assert_eq!(stream.wgc_pacing.group_frames, 2);
    assert_eq!(stream.submitted, submitted);
    assert_eq!(stream.dropped, 1);
}

#[test]
fn constant_rate_cached_reuse_does_not_drive_wgc_pacing() {
    let (mut pipeline, mut runtime, mut plane) = setup();
    let mut request = open();
    let Operation::Open {
        capture_provider,
        constant_rate,
        configuration,
        ..
    } = &mut request
    else {
        unreachable!();
    };
    *capture_provider = CaptureProvider::Wgc;
    *constant_rate = true;
    configuration.width = 16;
    configuration.height = 16;
    configuration.fps = 60;
    configuration.bitrate = 100_000;
    pipeline.providers.insert(CaptureProvider::Wgc);
    pipeline.handle("alice", 99, request, &mut |command| runtime.send(command));
    tick(&mut pipeline, &mut runtime, &mut plane, 5);
    assert!(pipeline.streams[&1].last_pixels.is_some());

    pipeline.streams.get_mut(&1).unwrap().next_frame = Instant::now();
    tick(&mut pipeline, &mut runtime, &mut plane, 1);

    assert_eq!(pipeline.streams[&1].wgc_pacing.group_frames, 0);
}

#[test]
fn v1_2_constant_rate_reuses_advance_the_grid_without_reanchoring() {
    let (mut pipeline, mut runtime, mut plane) = setup();
    let mut request = open();
    let Operation::Open {
        capture_provider,
        constant_rate,
        configuration,
        ..
    } = &mut request
    else {
        unreachable!();
    };
    *capture_provider = CaptureProvider::Wgc;
    *constant_rate = true;
    configuration.width = 16;
    configuration.height = 16;
    configuration.fps = 60;
    configuration.bitrate = 100_000;
    pipeline.providers.insert(CaptureProvider::Wgc);
    plane.freshness_api = true;
    pipeline.handle("alice", 99, request, &mut |command| runtime.send(command));
    tick(&mut pipeline, &mut runtime, &mut plane, 5);

    assert_eq!(pipeline.streams[&1].wgc_pacing.group_frames, 1);
    let first_scheduled_slot = pipeline.streams[&1].next_frame;

    plane.capture_reused = true;
    pipeline.streams.get_mut(&1).unwrap().next_frame = Instant::now();
    tick(&mut pipeline, &mut runtime, &mut plane, 1);

    assert_eq!(pipeline.streams[&1].wgc_pacing.group_frames, 2);
    let repeated_scheduled_slot = pipeline.streams[&1].next_frame;
    assert_eq!(
        repeated_scheduled_slot.duration_since(first_scheduled_slot),
        Duration::from_nanos(16_666_667)
    );

    plane.capture_reused = false;
    pipeline.streams.get_mut(&1).unwrap().next_frame = Instant::now();
    tick(&mut pipeline, &mut runtime, &mut plane, 1);
    assert_eq!(pipeline.streams[&1].wgc_pacing.group_frames, 3);
    assert!(pipeline.streams[&1].next_frame > repeated_scheduled_slot);
}

#[test]
fn v1_3_constant_rate_capture_timestamp_reanchors_after_cached_reuse() {
    let (mut pipeline, mut runtime, mut plane) = setup();
    let mut request = open();
    let Operation::Open {
        capture_provider,
        constant_rate,
        configuration,
        ..
    } = &mut request
    else {
        unreachable!();
    };
    *capture_provider = CaptureProvider::Wgc;
    *constant_rate = true;
    configuration.width = 16;
    configuration.height = 16;
    configuration.fps = 60;
    configuration.bitrate = 100_000;
    pipeline.providers.insert(CaptureProvider::Wgc);
    pipeline.handle("alice", 99, request, &mut |command| runtime.send(command));
    tick(&mut pipeline, &mut runtime, &mut plane, 4);

    let opened_at = pipeline.streams[&1].opened_at;
    plane.capture_timestamp_api = true;
    plane.capture_pacing_timestamp_us = 100_000;
    plane.capture_observed_at = Some(opened_at + Duration::from_millis(10));
    tick(&mut pipeline, &mut runtime, &mut plane, 1);
    assert_eq!(pipeline.streams[&1].wgc_pacing.group_frames, 1);

    let missed_slot = pipeline.streams[&1].next_frame.duration_since(opened_at);
    pipeline
        .streams
        .get_mut(&1)
        .unwrap()
        .wgc_pacing
        .capture_missed(missed_slot);
    plane.capture_reused = true;
    pipeline.streams.get_mut(&1).unwrap().next_frame = Instant::now();
    tick(&mut pipeline, &mut runtime, &mut plane, 1);
    assert_eq!(pipeline.streams[&1].wgc_pacing.group_frames, 0);

    plane.capture_reused = false;
    plane.capture_pacing_timestamp_us = 133_500;
    plane.capture_observed_at = Some(opened_at + Duration::from_micros(51_500));
    pipeline.streams.get_mut(&1).unwrap().next_frame = Instant::now();
    tick(&mut pipeline, &mut runtime, &mut plane, 1);

    let stream = &pipeline.streams[&1];
    assert_eq!(stream.wgc_pacing.group_frames, 1);
    assert_eq!(
        stream.next_frame.duration_since(opened_at),
        Duration::from_nanos(59_999_998)
    );
}

#[test]
fn wgc_source_clock_jump_does_not_stall_running_capture() {
    let (mut pipeline, mut runtime, mut plane) = setup();
    let mut request = open();
    let Operation::Open {
        capture_provider,
        configuration,
        ..
    } = &mut request
    else {
        unreachable!();
    };
    *capture_provider = CaptureProvider::Wgc;
    configuration.width = 16;
    configuration.height = 16;
    configuration.fps = 60;
    configuration.bitrate = 100_000;
    pipeline.providers.insert(CaptureProvider::Wgc);
    pipeline.handle("alice", 99, request, &mut |command| runtime.send(command));
    tick(&mut pipeline, &mut runtime, &mut plane, 4);

    let opened_at = pipeline.streams[&1].opened_at;
    plane.capture_timestamp_api = true;
    plane.capture_pacing_timestamp_us = 100_000;
    plane.capture_observed_at = Some(opened_at + Duration::from_millis(10));
    tick(&mut pipeline, &mut runtime, &mut plane, 1);

    let missed_slot = pipeline.streams[&1].next_frame.duration_since(opened_at);
    pipeline
        .streams
        .get_mut(&1)
        .unwrap()
        .wgc_pacing
        .capture_missed(missed_slot);

    plane.capture_pacing_timestamp_us = 10_000_000;
    plane.capture_observed_at = Some(opened_at + Duration::from_millis(30));
    pipeline.streams.get_mut(&1).unwrap().next_frame = Instant::now();
    tick(&mut pipeline, &mut runtime, &mut plane, 1);

    let stream = &pipeline.streams[&1];
    assert!(matches!(stream.stage, Stage::Running));
    assert_eq!(stream.wgc_pacing.group_frames, 1);
    assert!(stream.next_frame < opened_at + Duration::from_millis(100));
}

fn touch_surface() -> Value {
    json!({
        "width": 1920,
        "height": 1080,
        "logical_width": 1920,
        "logical_height": 1080
    })
}

fn portrait_geometry() -> CaptureGeometry {
    CaptureGeometry::new(
        DesktopRect::new(-768, 0, 768, 1024).unwrap(),
        DesktopRect::new(-768, 0, 2688, 1080).unwrap(),
    )
    .unwrap()
}

fn portrait_open(operation_id: &str) -> Operation {
    let mut request = open();
    let Operation::Open {
        configuration,
        operation_id: id,
        ..
    } = &mut request
    else {
        unreachable!();
    };
    configuration.width = 768;
    configuration.height = 1024;
    *id = Some(operation_id.into());
    request
}

#[test]
fn portrait_dxgi_touch_port_tracks_verified_geometry_through_lifecycle() {
    let geometry = portrait_geometry();
    let surface = json!({
        "width": 768, "height": 1024,
        "logical_width": 768, "logical_height": 1024
    });
    let (mut pipeline, mut runtime, mut plane) = setup();
    runtime.capture_geometry = Some(json!(geometry));
    runtime.capture_touch_surface = Some(surface.clone());
    pipeline.handle(
        "alice",
        99,
        portrait_open("portrait-dxgi"),
        &mut |command| runtime.send(command),
    );
    tick(&mut pipeline, &mut runtime, &mut plane, 4);
    let opened = &runtime.completed[0].1;
    let port = json!({
        "width": 768, "height": 1024,
        "logical_width": 768, "logical_height": 1024,
        "client_offset_x": 0.0, "client_offset_y": 0.0
    });
    assert_eq!(opened["state"], "running");
    assert_eq!(opened["desktop_geometry"], json!(geometry));
    assert_eq!(opened["touch_port"], port);
    assert_eq!(plane.geometry_checks, vec![Some(geometry); 2]);

    // The provider's later state cannot change the stream's advertised map.
    runtime.capture_touch_surface = Some(json!({
        "width": 1024, "height": 768,
        "logical_width": 1024, "logical_height": 768
    }));
    pipeline.handle(
        "alice",
        100,
        Operation::Lookup {
            operation_id: "portrait-dxgi".into(),
        },
        &mut |command| runtime.send(command),
    );
    assert_eq!(runtime.completed.last().unwrap().1["touch_port"], port);
    pipeline.handle(
        "alice",
        101,
        Operation::Status { stream: Some(1) },
        &mut |command| runtime.send(command),
    );
    assert_eq!(
        runtime.completed.last().unwrap().1["streams"][0]["touch_port"],
        port
    );
    pipeline.handle(
        "bob",
        102,
        Operation::Lookup {
            operation_id: "portrait-dxgi".into(),
        },
        &mut |command| runtime.send(command),
    );
    assert_eq!(runtime.completed.last().unwrap().1["code"], "not_found");

    // Both the requested stream and verified physical output must match.
    for (request, output_width, stream_width) in [
        (portrait_open("stream-size-mismatch"), 768, 800),
        (portrait_open("output-size-mismatch"), 800, 768),
    ] {
        let (mut pipeline, mut runtime, mut plane) = setup();
        let output = CaptureGeometry::new(
            DesktopRect::new(-768, 0, output_width, 1024).unwrap(),
            geometry.virtual_desktop,
        )
        .unwrap();
        runtime.capture_geometry = Some(json!(output));
        runtime.capture_touch_surface = Some(surface.clone());
        let mut request = request;
        if let Operation::Open { configuration, .. } = &mut request {
            configuration.width = stream_width;
        }
        pipeline.handle("alice", 99, request, &mut |command| runtime.send(command));
        tick(&mut pipeline, &mut runtime, &mut plane, 4);
        assert_eq!(runtime.completed[0].1["state"], "running");
        assert!(runtime.completed[0].1.get("touch_port").is_none());
    }

    let (mut pipeline, mut runtime, mut plane) = setup();
    runtime.capture_geometry = Some(json!(geometry));
    runtime.capture_touch_surface = Some(json!({
        "width": 768, "height": 1024,
        "logical_width": 0, "logical_height": 1024
    }));
    pipeline.handle(
        "alice",
        99,
        portrait_open("malformed-portrait"),
        &mut |command| runtime.send(command),
    );
    tick(&mut pipeline, &mut runtime, &mut plane, 12);
    assert_eq!(
        runtime.completed[0].1["code"],
        "invalid_capture_touch_surface"
    );
    assert!(runtime.commands.iter().any(|command| matches!(command,
        Command::Request {service,payload,..} if service == CAPTURE && payload["action"] == "close" && payload["stream"] == 41
    )));
    assert!(runtime.commands.iter().all(|command| !matches!(command,
        Command::Request {service,payload,..} if service == ENCODE && payload["action"] == "open"
    )));
}

#[test]
fn wgc_source_clock_ahead_of_callback_keeps_running_cadence() {
    let (mut pipeline, mut runtime, mut plane) = setup();
    let mut request = open();
    let Operation::Open {
        capture_provider,
        configuration,
        ..
    } = &mut request
    else {
        unreachable!();
    };
    *capture_provider = CaptureProvider::Wgc;
    configuration.width = 16;
    configuration.height = 16;
    configuration.fps = 60;
    configuration.bitrate = 100_000;
    pipeline.providers.insert(CaptureProvider::Wgc);
    pipeline.handle("alice", 99, request, &mut |command| runtime.send(command));
    tick(&mut pipeline, &mut runtime, &mut plane, 4);

    let opened_at = pipeline.streams[&1].opened_at;
    plane.capture_timestamp_api = true;
    plane.capture_pacing_timestamp_us = 100_000;
    plane.capture_observed_at = Some(opened_at + Duration::from_millis(10));
    tick(&mut pipeline, &mut runtime, &mut plane, 1);

    let missed_slot = pipeline.streams[&1].next_frame.duration_since(opened_at);
    pipeline
        .streams
        .get_mut(&1)
        .unwrap()
        .wgc_pacing
        .capture_missed(missed_slot);

    // The source clock jumps 150 ms while the next callback arrives at 30 ms.
    // A deadline derived from that future timestamp would pause this stream.
    plane.capture_pacing_timestamp_us = 250_000;
    plane.capture_observed_at = Some(opened_at + Duration::from_millis(30));
    pipeline.streams.get_mut(&1).unwrap().next_frame = Instant::now();
    tick(&mut pipeline, &mut runtime, &mut plane, 1);

    let stream = &pipeline.streams[&1];
    assert!(matches!(stream.stage, Stage::Running));
    assert_eq!(stream.wgc_pacing.group_frames, 1);
    assert!(stream.next_frame < opened_at + Duration::from_millis(70));
}

#[test]
fn legacy_capture_without_geometry_remains_supported_and_omits_metadata() {
    let (mut pipeline, mut runtime, mut plane) = setup();
    pipeline.handle("alice", 99, open(), &mut |command| runtime.send(command));
    tick(&mut pipeline, &mut runtime, &mut plane, 4);

    assert_eq!(pipeline.streams[&1].stage as u8, Stage::Running as u8);
    assert_eq!(plane.geometry_checks, vec![None, None]);
    assert!(runtime.completed[0].1.get("desktop_geometry").is_none());
    assert!(runtime.completed[0].1.get("touch_port").is_none());
}

#[test]
fn capture_touch_surface_produces_port_without_inference_from_desktop_geometry() {
    let (mut pipeline, mut runtime, mut plane) = setup();
    runtime.capture_geometry = Some(json!(geometry()));
    pipeline.handle("alice", 99, open(), &mut |command| runtime.send(command));
    tick(&mut pipeline, &mut runtime, &mut plane, 4);

    assert_eq!(
        runtime.completed[0].1["desktop_geometry"],
        json!(geometry())
    );
    assert!(runtime.completed[0].1.get("touch_port").is_none());

    let (mut pipeline, mut runtime, mut plane) = setup();
    runtime.capture_touch_surface = Some(touch_surface());
    pipeline.handle("alice", 99, open(), &mut |command| runtime.send(command));
    tick(&mut pipeline, &mut runtime, &mut plane, 4);
    assert!(runtime.completed[0].1.get("touch_port").is_none());

    let (mut pipeline, mut runtime, mut plane) = setup();
    runtime.capture_geometry = Some(json!(geometry()));
    runtime.capture_touch_surface = Some(touch_surface());
    pipeline.handle("alice", 99, open(), &mut |command| runtime.send(command));
    tick(&mut pipeline, &mut runtime, &mut plane, 4);

    assert_eq!(
        runtime.completed[0].1["touch_port"],
        json!({
            "width": 1920, "height": 1080,
            "logical_width": 1920, "logical_height": 1080,
            "client_offset_x": 0.0, "client_offset_y": 0.0
        })
    );
    assert_eq!(
        runtime.completed[0].1["desktop_geometry"],
        json!(geometry())
    );

    let (mut pipeline, mut runtime, mut plane) = setup();
    runtime.capture_geometry = Some(json!(geometry()));
    runtime.capture_touch_surface = Some(json!({
        "width": 1440, "height": 1080,
        "logical_width": 1440, "logical_height": 1080
    }));
    pipeline.handle("alice", 99, open(), &mut |command| runtime.send(command));
    tick(&mut pipeline, &mut runtime, &mut plane, 4);
    assert!(runtime.completed[0].1.get("touch_port").is_none());
}

#[test]
fn capture_touch_surface_must_match_verified_output_rectangle() {
    let (mut pipeline, mut runtime, mut plane) = setup();
    let mismatched_geometry = CaptureGeometry::new(
        DesktopRect::new(-1920, 0, 1600, 900).unwrap(),
        geometry().virtual_desktop,
    )
    .unwrap();
    runtime.capture_geometry = Some(json!(mismatched_geometry));
    runtime.capture_touch_surface = Some(touch_surface());
    let mut request = open();
    if let Operation::Open { operation_id, .. } = &mut request {
        *operation_id = Some("mismatched-touch-surface".into());
    }
    pipeline.handle("alice", 99, request, &mut |command| runtime.send(command));
    tick(&mut pipeline, &mut runtime, &mut plane, 4);

    assert!(matches!(pipeline.streams[&1].stage, Stage::Running));
    assert_eq!(plane.geometry_checks, vec![Some(mismatched_geometry); 2]);
    assert_eq!(
        runtime.completed[0].1["desktop_geometry"],
        json!(mismatched_geometry)
    );
    assert!(runtime.completed[0].1.get("touch_port").is_none());

    pipeline.handle(
        "alice",
        100,
        Operation::Status { stream: Some(1) },
        &mut |command| runtime.send(command),
    );
    assert!(
        runtime.completed.last().unwrap().1["streams"][0]
            .get("touch_port")
            .is_none()
    );
    pipeline.handle(
        "alice",
        101,
        Operation::Lookup {
            operation_id: "mismatched-touch-surface".into(),
        },
        &mut |command| runtime.send(command),
    );
    assert!(
        runtime
            .completed
            .last()
            .unwrap()
            .1
            .get("touch_port")
            .is_none()
    );
    tick(&mut pipeline, &mut runtime, &mut plane, 1);
    assert!(matches!(pipeline.streams[&1].stage, Stage::Running));
    assert!(pipeline.streams[&1].response(1).get("touch_port").is_none());
}

#[test]
fn shared_dmabuf_source_reports_the_exact_fitted_input_rectangle() {
    let source = json!({"width":1920,"height":1080,"frame_transport":"dmabuf"});
    let configuration: Configuration =
        serde_json::from_value(json!({"width":640,"height":480,"fps":60,"bitrate":1_000_000}))
            .unwrap();
    let port = capture_touch_port(
        &source,
        &configuration,
        Some(geometry()),
        CaptureProvider::Vkms,
        None,
    )
    .unwrap()
    .unwrap();
    assert_eq!(
        port,
        json!({"width":640,"height":480,"logical_width":1920,"logical_height":1080,"client_offset_x":0.0,"client_offset_y":60.0,"content_width":640,"content_height":360})
    );
    let unknown = json!({"frame_transport":"dmabuf"});
    assert!(
        capture_touch_port(
            &unknown,
            &configuration,
            Some(geometry()),
            CaptureProvider::Vkms,
            None
        )
        .unwrap()
        .is_none()
    );
    let mismatch = json!({"width":1920,"height":1000,"frame_transport":"dmabuf"});
    assert_eq!(
        capture_touch_port(
            &mismatch,
            &configuration,
            Some(geometry()),
            CaptureProvider::Vkms,
            None
        ),
        Err("capture_geometry_changed")
    );
}

#[test]
fn malformed_capture_touch_surface_fails_before_encoder_open_and_closes_capture() {
    let valid = touch_surface();
    let mut malformed = Vec::new();
    for field in ["width", "height", "logical_width", "logical_height"] {
        let mut zero = valid.clone();
        zero[field] = json!(0);
        malformed.push(zero);
        let mut negative = valid.clone();
        negative[field] = json!(-1);
        malformed.push(negative);
        let mut too_large = valid.clone();
        too_large[field] = json!(u64::from(u32::MAX) + 1);
        malformed.push(too_large);
        let mut fractional = valid.clone();
        fractional[field] = json!(1.5);
        malformed.push(fractional);
    }
    for missing in ["width", "logical_height"] {
        let mut value = valid.clone();
        value.as_object_mut().unwrap().remove(missing);
        malformed.push(value);
    }
    let mut extra = valid.clone();
    extra["unexpected"] = json!(true);
    malformed.extend([extra, Value::Null, json!([])]);

    for touch_surface in malformed {
        let (mut pipeline, mut runtime, mut plane) = setup();
        runtime.capture_touch_surface = Some(touch_surface.clone());
        pipeline.handle("alice", 99, open(), &mut |command| runtime.send(command));
        tick(&mut pipeline, &mut runtime, &mut plane, 12);
        assert_eq!(
            runtime.completed[0].1["code"], "invalid_capture_touch_surface",
            "{touch_surface}"
        );
        assert!(runtime.commands.iter().all(|command| !matches!(command,
            Command::Request { service, payload, .. }
                if service == ENCODE && payload["action"] == "open"
        )));
        assert!(runtime.commands.iter().any(|command| matches!(command,
            Command::Request { service, payload, .. }
                if service == CAPTURE && payload["action"] == "close" && payload["stream"] == 41
        )));
    }
}

#[test]
fn touch_port_is_immutable_after_capture_open() {
    let (mut pipeline, mut runtime, mut plane) = setup();
    runtime.capture_geometry = Some(json!(geometry()));
    runtime.capture_touch_surface = Some(touch_surface());
    let mut request = open();
    if let Operation::Open { operation_id, .. } = &mut request {
        *operation_id = Some("touch-port".into());
    }
    pipeline.handle("alice", 99, request, &mut |command| runtime.send(command));
    tick(&mut pipeline, &mut runtime, &mut plane, 4);
    let original = runtime.completed[0].1["touch_port"].clone();

    runtime.capture_touch_surface = Some(json!({
        "width": 800, "height": 600, "logical_width": 800, "logical_height": 600
    }));
    pipeline.handle(
        "alice",
        100,
        Operation::Status { stream: Some(1) },
        &mut |command| runtime.send(command),
    );
    assert_eq!(
        runtime.completed.last().unwrap().1["streams"][0]["touch_port"],
        original
    );
    pipeline.handle(
        "alice",
        101,
        Operation::Lookup {
            operation_id: "touch-port".into(),
        },
        &mut |command| runtime.send(command),
    );
    assert_eq!(runtime.completed.last().unwrap().1["touch_port"], original);
    tick(&mut pipeline, &mut runtime, &mut plane, 2);
    assert_eq!(pipeline.streams[&1].response(1)["touch_port"], original);
}

#[test]
fn malformed_capture_geometry_fails_before_encoder_open_and_closes_capture() {
    let (mut pipeline, mut runtime, mut plane) = setup();
    runtime.capture_geometry = Some(json!({
        "output":{"left":0,"top":0,"width":0,"height":1080},
        "virtual_desktop":{"left":0,"top":0,"width":1920,"height":1080}
    }));
    pipeline.handle("alice", 99, open(), &mut |command| runtime.send(command));
    tick(&mut pipeline, &mut runtime, &mut plane, 12);

    assert!(runtime.commands.iter().all(|command| !matches!(command,
        Command::Request { service, payload, .. }
            if service == ENCODE && payload["action"] == "open"
    )));
    assert!(runtime.commands.iter().any(|command| matches!(command,
        Command::Request { service, payload, .. }
            if service == CAPTURE && payload["action"] == "close" && payload["stream"] == 41
    )));
    assert_eq!(runtime.completed[0].1["code"], "invalid_capture_geometry");
}

#[test]
fn initial_native_geometry_mismatch_fails_before_encoder_activation() {
    let (mut pipeline, mut runtime, mut plane) = setup();
    runtime.capture_geometry = Some(json!(geometry()));
    plane
        .geometry_results
        .push_back(Err("capture_geometry_changed"));
    pipeline.handle("alice", 99, open(), &mut |command| runtime.send(command));
    tick(&mut pipeline, &mut runtime, &mut plane, 12);

    assert_eq!(plane.geometry_checks, vec![Some(geometry())]);
    assert_eq!(plane.calls, 0);
    assert!(runtime.commands.iter().all(|command| !matches!(command,
        Command::Request { service, payload, .. }
            if service == ENCODE && payload["action"] == "open"
    )));
    assert_eq!(runtime.completed[0].1["code"], "capture_geometry_changed");
}

#[test]
fn geometry_change_during_encoder_open_prevents_pipeline_activation() {
    let (mut pipeline, mut runtime, mut plane) = setup();
    runtime.capture_geometry = Some(json!(geometry()));
    plane
        .geometry_results
        .push_back(Ok(GeometryProgress::Ready));
    plane
        .geometry_results
        .push_back(Err("capture_geometry_changed"));
    pipeline.handle("alice", 99, open(), &mut |command| runtime.send(command));
    tick(&mut pipeline, &mut runtime, &mut plane, 4);

    assert_eq!(pipeline.streams[&1].stage as u8, Stage::FindEncoder as u8);
    assert_eq!(pipeline.streams[&1].session, Some(51));
    assert_eq!(plane.calls, 0);
    tick(&mut pipeline, &mut runtime, &mut plane, 12);
    assert!(runtime.commands.iter().any(|command| matches!(command,
        Command::Request { service, payload, .. }
            if service == ENCODE && payload["action"] == "close" && payload["session_id"] == 51
    )));
    assert!(runtime.commands.iter().any(|command| matches!(command,
        Command::Request { service, payload, .. }
            if service == CAPTURE && payload["action"] == "close" && payload["stream"] == 41
    )));
    assert_eq!(runtime.completed[0].1["code"], "capture_geometry_changed");
}

#[test]
fn busy_geometry_defers_activation_without_reopening_encoder() {
    let (mut pipeline, mut runtime, mut plane) = setup();
    runtime.capture_geometry = Some(json!(geometry()));
    plane
        .geometry_results
        .push_back(Ok(GeometryProgress::Ready));
    plane.geometry_results.push_back(Ok(GeometryProgress::Busy));
    plane
        .geometry_results
        .push_back(Ok(GeometryProgress::Ready));
    pipeline.handle("alice", 99, open(), &mut |command| runtime.send(command));
    tick(&mut pipeline, &mut runtime, &mut plane, 4);

    assert_eq!(pipeline.streams[&1].stage as u8, Stage::Activating as u8);
    assert!(runtime.completed.is_empty());
    tick(&mut pipeline, &mut runtime, &mut plane, 1);
    assert_eq!(pipeline.streams[&1].stage as u8, Stage::Running as u8);
    assert_eq!(runtime.completed[0].1["stream"], 1);
    assert_eq!(
        runtime
            .commands
            .iter()
            .filter(|command| matches!(command,
                Command::Request { service, payload, .. }
                    if service == ENCODE && payload["action"] == "open"
            ))
            .count(),
        1
    );
}

fn runtime_geometry_failure(code: &'static str) {
    let (mut pipeline, mut runtime, mut plane) = setup();
    runtime.capture_geometry = Some(json!(geometry()));
    plane
        .geometry_results
        .push_back(Ok(GeometryProgress::Ready));
    plane
        .geometry_results
        .push_back(Ok(GeometryProgress::Ready));
    plane.geometry_results.push_back(Err(code));
    pipeline.handle("alice", 99, open(), &mut |command| runtime.send(command));
    tick(&mut pipeline, &mut runtime, &mut plane, 4);
    assert_eq!(pipeline.streams[&1].stage as u8, Stage::Running as u8);
    assert_eq!(
        runtime.completed[0].1["desktop_geometry"],
        json!(geometry())
    );

    tick(&mut pipeline, &mut runtime, &mut plane, 1);
    assert_eq!(pipeline.streams[&1].stage as u8, Stage::FindEncoder as u8);
    assert_eq!(pipeline.streams[&1].error, Some(code));
    assert_eq!(plane.calls, 0, "no frame is read after geometry failure");
    unsafe extern "C" fn reject_packet(
        _: *mut std::ffi::c_void,
        _: *const amaterasu_media::EncodedPacket,
    ) -> amaterasu_module_sdk::abi::Status {
        amaterasu_module_sdk::abi::STATUS_INTERNAL_ERROR
    }
    let sink = amaterasu_media::PacketSink {
        context: std::ptr::null_mut(),
        write: reject_packet,
    };
    // SAFETY: the sink callback and its null-unused context live for this call.
    assert_eq!(
        unsafe { pipeline.queues.lock().unwrap().receive("alice", 1, sink) },
        amaterasu_media::MEDIA_CLOSED
    );
}

#[test]
fn runtime_geometry_change_stops_delivery_before_reading_another_frame() {
    runtime_geometry_failure("capture_geometry_changed");
}

#[test]
fn runtime_geometry_loss_stops_delivery_before_reading_another_frame() {
    runtime_geometry_failure("capture_closed");
}

#[test]
fn required_reference_frame_limit_rejects_unconfirmed_encoder() {
    let (mut pipeline, mut runtime, mut plane) = setup();
    runtime.omit_reference_metadata = true;
    let mut operation = open();
    let Operation::Open { configuration, .. } = &mut operation else {
        unreachable!();
    };
    configuration.max_reference_frames = 1;
    pipeline.handle("alice", 99, operation, &mut |command| runtime.send(command));
    tick(&mut pipeline, &mut runtime, &mut plane, 12);
    assert_eq!(
        runtime.completed[0].1["code"],
        "reference_frame_constraint_unavailable"
    );
    assert!(pipeline.streams.is_empty());
    assert_eq!(plane.calls, 0);
}

#[test]
fn changed_reference_frame_limit_conflicts_with_open_operation() {
    let (mut pipeline, mut runtime, _plane) = setup();
    let mut original = open();
    let Operation::Open { operation_id, .. } = &mut original else {
        unreachable!();
    };
    *operation_id = Some("same-open".into());
    pipeline.handle("alice", 99, original, &mut |command| runtime.send(command));

    let mut changed = open();
    let Operation::Open {
        operation_id,
        configuration,
        ..
    } = &mut changed
    else {
        unreachable!();
    };
    *operation_id = Some("same-open".into());
    configuration.max_reference_frames = 1;
    pipeline.handle("alice", 100, changed, &mut |command| runtime.send(command));
    assert_eq!(
        runtime.completed.last().unwrap().1["code"],
        "operation_conflict"
    );
}

fn tick(pipeline: &mut Pipeline, runtime: &mut Runtime, plane: &mut FakePlane, count: usize) {
    for _ in 0..count {
        pipeline.tick(plane, &mut |command| runtime.send(command));
    }
}

#[test]
fn hdr_encoder_configuration_preserves_requested_range() {
    let Operation::Open {
        mut configuration, ..
    } = open()
    else {
        unreachable!()
    };
    configuration.color_mode = ColorMode::Bt601Full;
    configuration.video_stream_format = amaterasu_module_sdk::VideoStreamFormat {
        codec: amaterasu_module_sdk::VideoCodec::Hevc,
        bit_depth: 10,
        chroma_sampling: Default::default(),
        dynamic_range: amaterasu_module_sdk::DynamicRange::Hdr,
    };
    let hdr = encoder::configuration_for_encoder(&configuration);
    assert_eq!(hdr.color_mode, ColorMode::Bt601Full);
    assert_eq!(hdr.video_stream_format, configuration.video_stream_format);
    assert_eq!(configuration.color_mode, ColorMode::Bt601Full);
    configuration.video_stream_format.dynamic_range = amaterasu_module_sdk::DynamicRange::Sdr;
    assert_eq!(
        encoder::configuration_for_encoder(&configuration).color_mode,
        ColorMode::Bt601Full
    );
}

#[test]
fn gpu_processing_is_kept_out_of_encoder_probe_and_open_contracts() {
    let selected = json!({"service":"example.processor/1", "enabled":true,
        "source_hdr_required":false, "settings":{"strength":7}});
    let mut operation = auto_open();
    let Operation::Open { configuration, .. } = &mut operation else {
        unreachable!()
    };
    configuration.gpu_processing = Some(serde_json::from_value(selected.clone()).unwrap());
    let (mut pipeline, mut runtime, mut plane) = setup();
    pipeline.handle("alice", 99, operation, &mut |command| runtime.send(command));
    tick(&mut pipeline, &mut runtime, &mut plane, 100);
    assert_eq!(plane.gpu_configurations, vec![(1, Some(selected))]);
    for action in ["probe", "open"] {
        let payload = runtime
            .commands
            .iter()
            .find_map(|command| match command {
                Command::Request {
                    service, payload, ..
                } if service == ENCODE && payload["action"] == action => Some(payload),
                _ => None,
            })
            .expect("encoder request must be reached");
        assert!(payload["configuration"].get("gpu_processing").is_none());
    }
    assert!(plane.calls > 0);
}

#[test]
fn gpu_settings_are_admitted_once_before_frames_and_failures_stop_open() {
    let selected = json!({"service":"example.processor/1", "enabled":true,
        "source_hdr_required":false, "settings":{"strength":7}});
    let operation_with_processing = || {
        let mut operation = open();
        let Operation::Open { configuration, .. } = &mut operation else {
            unreachable!()
        };
        configuration.gpu_processing = Some(serde_json::from_value(selected.clone()).unwrap());
        operation
    };
    let (mut pipeline, mut runtime, mut plane) = setup();
    pipeline.handle("alice", 99, operation_with_processing(), &mut |command| {
        runtime.send(command)
    });
    tick(&mut pipeline, &mut runtime, &mut plane, 1);
    assert_eq!(plane.gpu_configurations, vec![(1, Some(selected.clone()))]);
    assert_eq!(
        plane.calls, 0,
        "settings must be admitted before frame processing"
    );
    tick(&mut pipeline, &mut runtime, &mut plane, 6);
    assert_eq!(
        plane.gpu_configurations.len(),
        1,
        "stream configuration is immutable"
    );
    assert!(plane.calls > 0);

    let (mut pipeline, mut runtime, mut plane) = setup();
    plane.gpu_configuration_failure = true;
    pipeline.handle("alice", 99, operation_with_processing(), &mut |command| {
        runtime.send(command)
    });
    tick(&mut pipeline, &mut runtime, &mut plane, 8);
    assert_eq!(plane.gpu_configurations, vec![(1, Some(selected))]);
    assert_eq!(
        plane.calls, 0,
        "rejected settings must never process a frame"
    );
    assert_eq!(
        runtime.open_effects, 0,
        "rejected settings must not open capture or encoder"
    );
    assert!(
        runtime
            .completed
            .iter()
            .any(|(_, reply)| reply["code"] == "gpu_processor_settings_rejected")
    );
}

#[test]
fn open_delegates_with_parent_and_running_pumps_native_plane() {
    let (mut pipeline, mut runtime, mut plane) = setup();
    pipeline.handle("alice", 99, open(), &mut |command| runtime.send(command));
    tick(&mut pipeline, &mut runtime, &mut plane, 4);
    assert_eq!(pipeline.streams[&1].stage as u8, Stage::Running as u8);
    assert_eq!(runtime.completed[0].1["stream"], 1);
    let encoder_open = runtime
        .commands
        .iter()
        .find_map(|command| match command {
            Command::Request {
                service, payload, ..
            } if service == ENCODE && payload["action"] == "open" => Some(payload),
            _ => None,
        })
        .unwrap();
    assert!(encoder_open.get("packet_boundaries").is_none());
    assert!(
        encoder_open["configuration"]
            .get("max_reference_frames")
            .is_none()
    );
    assert!(
        runtime
            .commands
            .iter()
            .filter_map(|command| if let Command::Request { parent, .. } = command {
                Some(parent)
            } else {
                None
            })
            .all(|parent| *parent == Some(99))
    );
    plane.dropped = true;
    tick(&mut pipeline, &mut runtime, &mut plane, 1);
    assert_eq!(pipeline.streams[&1].dropped, 1);
}

#[test]
fn running_video_emits_one_interval_summary_and_keeps_stream_running() {
    let (mut pipeline, mut runtime, mut plane) = setup();
    pipeline.handle("alice", 99, open(), &mut |command| runtime.send(command));
    tick(&mut pipeline, &mut runtime, &mut plane, 4);
    let mut window = DiagnosticWindow::new(Instant::now() - Duration::from_secs(11));
    window.record(&Progress {
        submitted: true,
        capture_callback_count: 1,
        capture_frame_count: 1,
        capture_callback_us: 500,
        encoder_submit_us: 100,
        ..Progress::default()
    });
    pipeline.streams.get_mut(&1).unwrap().diagnostics = Some(window);
    tick(&mut pipeline, &mut runtime, &mut plane, 2);
    let events: Vec<_> = runtime
        .commands
        .iter()
        .filter_map(|command| match command {
            Command::Log {
                level,
                target,
                message,
            } if target == "timing/video.pipeline" => {
                Some((*level, serde_json::from_str::<Value>(message).unwrap()))
            }
            _ => None,
        })
        .collect();
    assert_eq!(events.len(), 1);
    // A periodic window is a debug record; the default log keeps events.
    assert_eq!(
        events[0].0,
        amaterasu_module_sdk::diagnostics::WINDOW_LOG_LEVEL as u8
    );
    assert_eq!(events[0].1["event"], "video_stage_window");
    assert_eq!(events[0].1["target_fps"], 60);
    assert_eq!(events[0].1["pacing"], "timer");
    assert_eq!(
        events[0].1["presentation_pacing_cumulative"]["fresh_pushes"],
        0
    );
    assert_eq!(events[0].1["presentation_pacing_cumulative"]["repeats"], 0);
    assert_eq!(
        events[0].1["presentation_pacing_cumulative"]["coalesced"],
        0
    );
    assert_eq!(
        events[0].1["encoder_session"],
        pipeline.streams[&1].session.unwrap()
    );
    assert_eq!(
        events[0].1["encoder_service"],
        pipeline.streams[&1].encoder_service
    );
    assert_eq!(
        events[0].1["stage_timing_us"]["capture_callback"]["max_us"],
        500
    );
    assert_eq!(pipeline.streams[&1].stage, Stage::Running);
}

#[test]
fn timing_bookkeeping_never_waits_for_a_busy_queue_or_wraps() {
    let queues = Arc::new(Mutex::new(Queues::default()));
    let generation = queues.lock().unwrap().processing_generation();
    let guard = queues.lock().unwrap();
    record_processing_start(&queues, &generation, 1, 7);
    assert_eq!(generation.load(Ordering::Relaxed), 1);
    cancel_processing_start(&queues, &generation, 1, 7);
    assert_eq!(generation.load(Ordering::Relaxed), 2);
    generation.store(u64::MAX, Ordering::Relaxed);
    record_processing_start(&queues, &generation, 1, 7);
    assert_eq!(generation.load(Ordering::Relaxed), u64::MAX);
    drop(guard);
}

#[test]
fn cancelled_open_recovers_owned_ids_and_closes_without_parent() {
    let (mut pipeline, mut runtime, mut plane) = setup();
    pipeline.handle("alice", 99, open(), &mut |command| runtime.send(command));
    tick(&mut pipeline, &mut runtime, &mut plane, 1);
    runtime.cancelled = true;
    tick(&mut pipeline, &mut runtime, &mut plane, 9);
    assert!(pipeline.streams.is_empty());
    assert!(
        !runtime
            .commands
            .iter()
            .any(|command| matches!(command, Command::Cancel { .. }))
    );
    let observed = runtime
        .commands
        .iter()
        .position(|command| matches!(command, Command::TakeResult { request: 1 }))
        .unwrap();
    let released = runtime
        .commands
        .iter()
        .position(|command| matches!(command, Command::ReleaseResult { request: 1 }))
        .unwrap();
    let lookup = runtime.commands.iter().position(|command| matches!(command, Command::Request { payload, .. } if payload["action"] == "lookup")).unwrap();
    assert!(observed < released && released < lookup);
    let closes: Vec<_> = runtime
        .commands
        .iter()
        .filter_map(|command| {
            if let Command::Request {
                payload, parent, ..
            } = command
            {
                if payload["action"] == "close" {
                    Some((payload, parent))
                } else {
                    None
                }
            } else {
                None
            }
        })
        .collect();
    assert_eq!(closes.len(), 2);
    assert!(closes.iter().all(|(_, parent)| parent.is_none()));
    assert_eq!(closes[0].0["session_id"], 51);
    assert_eq!(closes[1].0["stream"], 41);
    assert_eq!(plane.calls, 0);
}

#[test]
fn lost_completion_does_not_keep_pipeline_running() {
    let (mut pipeline, mut runtime, mut plane) = setup();
    runtime.lost_complete = true;
    pipeline.handle("alice", 99, open(), &mut |command| runtime.send(command));
    tick(&mut pipeline, &mut runtime, &mut plane, 12);
    assert!(pipeline.streams.is_empty());
    assert_eq!(plane.calls, 0);
}

#[test]
fn wrong_owner_cannot_close_or_observe_stream() {
    let (mut pipeline, mut runtime, mut plane) = setup();
    pipeline.handle("alice", 99, open(), &mut |command| runtime.send(command));
    tick(&mut pipeline, &mut runtime, &mut plane, 4);
    pipeline.handle("bob", 100, Operation::Close { stream: 1 }, &mut |command| {
        runtime.send(command)
    });
    assert_eq!(runtime.completed.last().unwrap().1["code"], "not_found");
    pipeline.handle(
        "bob",
        101,
        Operation::Status { stream: None },
        &mut |command| runtime.send(command),
    );
    assert_eq!(runtime.completed.last().unwrap().1["streams"], json!([]));
    assert_eq!(pipeline.streams[&1].stage as u8, Stage::Running as u8);
}

#[test]
fn encoder_cleanup_failure_still_closes_capture_and_retains_failure() {
    let (mut pipeline, mut runtime, mut plane) = setup();
    pipeline.handle("alice", 99, open(), &mut |command| runtime.send(command));
    tick(&mut pipeline, &mut runtime, &mut plane, 4);
    runtime.fail_encoder_cleanup = true;
    pipeline.handle(
        "alice",
        100,
        Operation::Close { stream: 1 },
        &mut |command| runtime.send(command),
    );
    tick(&mut pipeline, &mut runtime, &mut plane, 20);
    assert_eq!(pipeline.streams[&1].stage as u8, Stage::Failed as u8);
    assert!(runtime.commands.iter().any(|command|matches!(command,Command::Request {service,payload,..} if service==CAPTURE && payload["action"]=="close")));
    assert_eq!(runtime.commands.iter().filter(|command|matches!(command,Command::Request {service,payload,..} if service==ENCODE && payload["action"]=="lookup")).count(),3);
}

#[test]
fn disabled_open_has_no_provider_calls() {
    for operation in [
        open(),
        serde_json::from_value(json!({
            "action":"open",
            "output":"disabled-test-output",
            "encoder":encoder_identity(),
            "configuration":open_configuration()
        }))
        .unwrap(),
    ] {
        let (mut pipeline, mut runtime, mut plane) = setup();
        pipeline.enabled = false;
        pipeline.handle("alice", 99, operation, &mut |command| runtime.send(command));
        tick(&mut pipeline, &mut runtime, &mut plane, 3);
        assert_eq!(runtime.completed[0].1["code"], "disabled");
        assert!(pipeline.streams.is_empty());
        assert!(pipeline.operations.is_empty());
        assert!(
            !runtime
                .commands
                .iter()
                .any(|command| matches!(command, Command::Request { .. }))
        );
        assert_eq!(plane.calls, 0);
    }
}

#[test]
fn lost_lower_accept_or_result_reconciles_without_repeating_open() {
    for accepted in [true, false] {
        let (mut pipeline, mut runtime, mut plane) = setup();
        runtime.lose_accept = accepted;
        runtime.lose_result = !accepted;
        pipeline.handle("alice", 99, open(), &mut |command| runtime.send(command));
        tick(&mut pipeline, &mut runtime, &mut plane, 12);
        assert!(pipeline.streams.is_empty());
        assert_eq!(plane.calls, 0);
        assert_eq!(runtime.open_effects, 1);
        assert!(runtime.commands.iter().any(|command| matches!(command,
            Command::Request {service,payload,parent:None,..} if service==CAPTURE && payload["action"]=="lookup")));
        assert!(runtime.commands.iter().any(|command| matches!(command,
            Command::Request {service,payload,parent:None,..} if service==CAPTURE && payload["stream"]==41 && payload["action"]=="close")));
    }
}

#[test]
fn repeated_close_does_not_cancel_or_restart_cleanup() {
    let (mut pipeline, mut runtime, mut plane) = setup();
    pipeline.handle("alice", 99, open(), &mut |command| runtime.send(command));
    tick(&mut pipeline, &mut runtime, &mut plane, 4);
    pipeline.handle(
        "alice",
        100,
        Operation::Close { stream: 1 },
        &mut |command| runtime.send(command),
    );
    tick(&mut pipeline, &mut runtime, &mut plane, 1);
    let pending = pipeline.streams[&1].pending;
    pipeline.handle(
        "alice",
        101,
        Operation::Close { stream: 1 },
        &mut |command| runtime.send(command),
    );
    assert_eq!(pipeline.streams[&1].pending, pending);
    assert!(
        !runtime
            .commands
            .iter()
            .any(|command| matches!(command, Command::Cancel { .. }))
    );
    tick(&mut pipeline, &mut runtime, &mut plane, 8);
    assert!(pipeline.streams.is_empty());
}

#[test]
fn shutdown_invalidates_delivery_and_enqueues_exact_known_closes() {
    use amaterasu_media::{EncodedPacket, MEDIA_CLOSED, PacketSink};
    use amaterasu_module_sdk::abi::{STATUS_OK, Status};
    unsafe extern "C" fn unused(_: *mut std::ffi::c_void, _: *const EncodedPacket) -> Status {
        STATUS_OK
    }
    let (mut pipeline, mut runtime, mut plane) = setup();
    pipeline.handle("alice", 99, open(), &mut |command| runtime.send(command));
    tick(&mut pipeline, &mut runtime, &mut plane, 4);
    pipeline.shutdown(&mut |command| runtime.send(command));
    assert!(!pipeline.enabled);
    assert!(pipeline.streams.is_empty());
    let sink = PacketSink {
        context: std::ptr::null_mut(),
        write: unused,
    };
    assert_eq!(
        unsafe { pipeline.queues.lock().unwrap().receive("alice", 1, sink) },
        MEDIA_CLOSED
    );
    let closes: Vec<_> = runtime
        .commands
        .iter()
        .filter_map(|command| match command {
            Command::Request {
                service,
                payload,
                parent: None,
                ..
            } if payload["action"] == "close" => Some((service, payload)),
            _ => None,
        })
        .collect();
    assert_eq!(closes.len(), 2);
    assert_eq!(closes[0].0, ENCODE);
    assert_eq!(closes[0].1["session_id"], 51);
    assert_eq!(closes[1].0, CAPTURE);
    assert_eq!(closes[1].1["stream"], 41);
}

#[test]
fn shutdown_settles_pending_open_and_ends_parent_without_replaying_it() {
    let (mut pipeline, mut runtime, mut plane) = setup();
    pipeline.handle("alice", 99, open(), &mut |command| runtime.send(command));
    tick(&mut pipeline, &mut runtime, &mut plane, 1);
    pipeline.shutdown(&mut |command| runtime.send(command));
    assert!(
        !runtime
            .commands
            .iter()
            .any(|command| matches!(command, Command::Cancel { request: 1 }))
    );
    assert!(
        runtime
            .commands
            .iter()
            .any(|command| matches!(command, Command::TakeResult { request: 1 }))
    );
    assert_eq!(
        runtime.completed.last().unwrap().1["code"],
        "video_shutdown"
    );
    assert_eq!(
        runtime
            .commands
            .iter()
            .filter(|command| matches!(command, Command::Request { .. }))
            .count(),
        1
    );
}

#[test]
fn release_failure_blocks_lookup_and_retains_retry_handle() {
    for release_failures in [1, 3] {
        let (mut pipeline, mut runtime, mut plane) = setup();
        pipeline.handle("alice", 99, open(), &mut |command| runtime.send(command));
        tick(&mut pipeline, &mut runtime, &mut plane, 1);
        runtime.cancelled = true;
        runtime.release_failures = release_failures;
        tick(&mut pipeline, &mut runtime, &mut plane, release_failures);
        assert_eq!(pipeline.streams[&1].unsettled, Some(1));
        assert!(!runtime.commands.iter().any(
            |command| matches!(command,Command::Request {payload,..} if payload["action"]=="lookup")
        ));
        tick(&mut pipeline, &mut runtime, &mut plane, 8);
        assert!(pipeline.streams.is_empty());
        assert_eq!(runtime.open_effects, 1);
    }
}

#[test]
fn unknown_accept_looks_up_admission_before_parent_completion() {
    let (mut pipeline, mut runtime, mut plane) = setup();
    runtime.lose_accept = true;
    runtime.parent_failures = 3;
    pipeline.handle("alice", 99, open(), &mut |command| runtime.send(command));
    tick(&mut pipeline, &mut runtime, &mut plane, 5);
    assert_eq!(pipeline.streams[&1].stage as u8, Stage::Failed as u8);
    assert!(pipeline.streams[&1].uncertain.is_none());
    assert!(
        runtime
            .commands
            .iter()
            .any(|command| matches!(command, Command::LookupRequest { .. }))
    );
    assert_eq!(
        runtime
            .commands
            .iter()
            .filter(|command| matches!(command, Command::Request { .. }))
            .count(),
        1
    );
    pipeline.handle(
        "alice",
        100,
        Operation::Close { stream: 1 },
        &mut |command| runtime.send(command),
    );
    tick(&mut pipeline, &mut runtime, &mut plane, 8);
    assert!(pipeline.streams.is_empty());
    assert_eq!(runtime.open_effects, 1);
}

#[test]
fn expired_dedup_cannot_replay_open_after_parent_termination() {
    let (mut pipeline, mut runtime, mut plane) = setup();
    runtime.lose_accept = true;
    pipeline.handle("alice", 99, open(), &mut |command| runtime.send(command));
    tick(&mut pipeline, &mut runtime, &mut plane, 1);
    runtime.operations.clear(); // Model broker's retention expiry after the lost reply.
    tick(&mut pipeline, &mut runtime, &mut plane, 8);
    assert!(!runtime.ended.contains(&99));
    assert_eq!(runtime.open_effects, 1);
    assert_eq!(pipeline.streams[&1].stage, Stage::Failed);
    assert!(pipeline.streams[&1].uncertain.is_some());
    assert!(
        runtime
            .commands
            .iter()
            .any(|command| matches!(command, Command::LookupRequest { .. }))
    );
    assert_eq!(runtime.commands.iter().filter(|command| matches!(command, Command::Request { payload, .. } if payload["action"] == "open")).count(), 1);
    assert!(!runtime.commands.iter().any(|command| matches!(command, Command::Request { payload, .. } if payload["action"] == "lookup")));
}

#[test]
fn x11_open_reenumerates_exact_current_output_and_never_falls_back() {
    let output_id = "x11:DP-1/000000a4";
    let (mut pipeline, mut runtime, mut plane) =
        setup_with_providers([CaptureProvider::X11, CaptureProvider::Wgc].into());
    runtime.capture_enumeration_override = Some(json!({
        "ok": true,
        "outputs": [x11_output(output_id, "DP-1", 1920, 1080)],
        "total": 1,
        "next_offset": null
    }));
    let mut operation = open();
    let Operation::Open {
        capture_provider,
        output,
        ..
    } = &mut operation
    else {
        unreachable!();
    };
    *capture_provider = CaptureProvider::X11;
    *output = output_id.into();
    pipeline.handle("alice", 99, operation, &mut |command| runtime.send(command));
    tick(&mut pipeline, &mut runtime, &mut plane, 12);

    assert_eq!(pipeline.streams[&1].stage as u8, Stage::Running as u8);
    let output_requests: Vec<_> = runtime
        .commands
        .iter()
        .filter_map(|command| match command {
            Command::Request {
                service, payload, ..
            } if service == CaptureProvider::X11.service() => Some(payload.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(output_requests[0]["action"], "enumerate");
    assert_eq!(output_requests[1]["action"], "open");
    assert_eq!(output_requests[1]["output"], output_id);
    assert!(
        !runtime
            .commands
            .iter()
            .any(|command| matches!(command, Command::Request { service, .. }
            if service == CaptureProvider::Wgc.service()))
    );
}

#[test]
fn x11_selection_rejects_stale_geometry_and_does_not_select_an_alternate_output() {
    let (mut pipeline, mut runtime, mut plane) =
        setup_with_providers([CaptureProvider::X11, CaptureProvider::Wgc].into());
    runtime.capture_enumeration_override = Some(json!({
        "ok": true,
        "outputs": [x11_output("x11:DP-1/000000a4", "DP-1", 1280, 720)],
        "total": 1,
        "next_offset": null
    }));
    let mut operation = open();
    let Operation::Open {
        capture_provider,
        output,
        ..
    } = &mut operation
    else {
        unreachable!();
    };
    *capture_provider = CaptureProvider::X11;
    *output = "x11:DP-1/000000a4".into();
    pipeline.handle("alice", 99, operation, &mut |command| runtime.send(command));
    tick(&mut pipeline, &mut runtime, &mut plane, 12);

    assert_eq!(
        runtime.completed[0].1["code"],
        "capture_dimensions_mismatch"
    );
    assert_eq!(plane.calls, 0);
    assert_eq!(runtime.open_effects, 0);
    assert_eq!(alternate_provider(CaptureProvider::X11), None);
}

#[test]
fn kms_open_reenumerates_exact_exportable_current_output_without_fallback() {
    let output_id = "kms:card1/conn=34/crtc=56/plane=78";
    let (mut pipeline, mut runtime, mut plane) =
        setup_with_providers([CaptureProvider::Kms, CaptureProvider::Wgc].into());
    runtime.capture_enumeration_override = Some(json!({
        "ok": true,
        "outputs": [kms_output(output_id, "card1", 1920, 1080)],
        "total": 1,
        "next_offset": null
    }));
    let mut operation = open();
    let Operation::Open {
        capture_provider,
        output,
        ..
    } = &mut operation
    else {
        unreachable!();
    };
    *capture_provider = CaptureProvider::Kms;
    *output = output_id.into();
    pipeline.handle("alice", 99, operation, &mut |command| runtime.send(command));
    tick(&mut pipeline, &mut runtime, &mut plane, 12);

    assert_eq!(pipeline.streams[&1].stage as u8, Stage::Running as u8);
    let output_requests: Vec<_> = runtime
        .commands
        .iter()
        .filter_map(|command| match command {
            Command::Request {
                service, payload, ..
            } if service == CaptureProvider::Kms.service() => Some(payload.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(output_requests[0]["action"], "enumerate");
    assert_eq!(output_requests[1]["action"], "open");
    assert_eq!(output_requests[1]["output"], output_id);
    assert!(
        !runtime
            .commands
            .iter()
            .any(|command| matches!(command, Command::Request { service, .. }
            if service == CaptureProvider::Wgc.service()))
    );
}

#[test]
fn kms_selection_rejects_non_exportable_or_stale_outputs() {
    let configuration = open_configuration();
    let output_id = "kms:card1/conn=34/crtc=56/plane=78";
    let valid = kms_output(
        output_id,
        "card1",
        configuration.width,
        configuration.height,
    );
    assert_eq!(
        kms_selection_output(
            &json!({"ok": true, "outputs": [valid.clone()], "next_offset": null}),
            output_id,
            &configuration
        ),
        Ok(())
    );

    let mut unsupported = valid.clone();
    unsupported["framebuffer_export_supported"] = json!(false);
    unsupported["readback_reason"] = json!("drm_format_or_geometry_unsupported");
    assert_eq!(
        kms_selection_output(
            &json!({"ok": true, "outputs": [unsupported], "next_offset": null}),
            output_id,
            &configuration
        ),
        Err("capture_output_unavailable")
    );
    assert_eq!(
        kms_selection_output(
            &json!({"ok": true, "outputs": [valid.clone(), valid], "next_offset": null}),
            output_id,
            &configuration
        ),
        Err("invalid_capture_selection")
    );
    assert_eq!(
        kms_selection_output(
            &json!({"ok": true, "outputs": [kms_output(output_id, "card1", 1280, 720)], "next_offset": null}),
            output_id,
            &configuration
        ),
        Err("capture_dimensions_mismatch")
    );
    assert_eq!(alternate_provider(CaptureProvider::Kms), None);
    assert_eq!(output_device_name(CaptureProvider::Kms, output_id), None);
    assert!(!valid_kms_output_id("kms:card00/conn=34/crtc=56/plane=78"));
    assert!(!valid_kms_output_id("kms:card1/conn=034/crtc=56/plane=78"));
}

#[test]
fn canonical_auto_falls_back_to_the_same_output_with_fresh_operation_ids() {
    let dxgi_id = format!("00000000:00000001/{}", r"\\.\DISPLAY1");
    let wgc_id = r"\\.\DISPLAY1";
    let providers = [CaptureProvider::Dxgi, CaptureProvider::Wgc].into();
    let (mut pipeline, mut runtime, mut plane) = setup_with_providers(providers);
    runtime
        .capture_open_errors
        .insert(CaptureProvider::Dxgi, "unsupported_platform");
    runtime
        .capture_outputs
        .insert(CaptureProvider::Wgc, vec![capture_output(wgc_id, wgc_id)]);

    pipeline.handle(
        "alice",
        99,
        canonical_open("auto", CaptureProvider::Dxgi, &dxgi_id),
        &mut |command| runtime.send(command),
    );
    tick(&mut pipeline, &mut runtime, &mut plane, 12);

    assert!(matches!(pipeline.streams[&1].stage, Stage::Running));
    assert_eq!(pipeline.streams[&1].provider, CaptureProvider::Wgc);
    assert_eq!(runtime.completed[0].1["output"], dxgi_id);
    assert_eq!(runtime.completed[0].1["capture_provider"], "wgc");
    let capture_opens: Vec<_> = runtime
        .commands
        .iter()
        .filter_map(|command| match command {
            Command::Request {
                service,
                payload,
                operation_id,
                ..
            } if capture_provider_for_service(service).is_some() && payload["action"] == "open" => {
                Some((service, payload, operation_id))
            }
            _ => None,
        })
        .collect();
    assert_eq!(capture_opens.len(), 2);
    assert_eq!(capture_opens[1].1["output"], wgc_id);
    assert_ne!(
        capture_opens[0].1["operation_id"],
        capture_opens[1].1["operation_id"]
    );
    assert_ne!(capture_opens[0].2, capture_opens[1].2);
    assert_eq!(
        runtime
            .commands
            .iter()
            .filter(|command| matches!(command, Command::Request { service, payload, .. } if service == CaptureProvider::Wgc.service() && payload["action"] == "enumerate"))
            .count(),
        1
    );
}

#[test]
fn auto_fallback_checks_every_enumeration_page_before_opening() {
    let dxgi_id = format!("00000000:00000001/{}", r"\\.\DISPLAY1");
    let providers = [CaptureProvider::Dxgi, CaptureProvider::Wgc].into();
    let (mut pipeline, mut runtime, mut plane) = setup_with_providers(providers);
    runtime
        .capture_open_errors
        .insert(CaptureProvider::Dxgi, "unsupported_platform");
    runtime.capture_page_size = Some(1);
    runtime.capture_outputs.insert(
        CaptureProvider::Wgc,
        [r"\\.\DISPLAY0", r"\\.\DISPLAY1", r"\\.\DISPLAY2"]
            .into_iter()
            .map(|id| capture_output(id, id))
            .collect(),
    );

    let mut request = canonical_open("auto", CaptureProvider::Dxgi, &dxgi_id);
    if let Operation::Open { operation_id, .. } = &mut request {
        *operation_id = Some("paged-fallback".into());
    }
    pipeline.handle("alice", 99, request, &mut |command| runtime.send(command));
    tick(&mut pipeline, &mut runtime, &mut plane, 18);

    assert!(matches!(pipeline.streams[&1].stage, Stage::Running));
    assert_eq!(pipeline.streams[&1].provider, CaptureProvider::Wgc);
    let alternate_requests: Vec<_> = runtime
        .commands
        .iter()
        .filter_map(|command| match command {
            Command::Request {
                service,
                payload,
                operation_id,
                ..
            } if service == CaptureProvider::Wgc.service() => Some((payload, operation_id)),
            _ => None,
        })
        .collect();
    assert_eq!(alternate_requests.len(), 4);
    assert_eq!(alternate_requests[0].0["action"], "enumerate");
    assert!(alternate_requests[0].0.get("offset").is_none());
    assert_eq!(alternate_requests[1].0["offset"], 1);
    assert_eq!(alternate_requests[2].0["offset"], 2);
    assert_eq!(alternate_requests[3].0["action"], "open");
    assert_eq!(alternate_requests[3].0["output"], r"\\.\DISPLAY1");
    assert_ne!(alternate_requests[0].1, alternate_requests[1].1);
    assert_ne!(alternate_requests[1].1, alternate_requests[2].1);

    let stream = &pipeline.streams[&1];
    let operation = stream.operation.clone();
    let capture_operation = stream.capture_operation.clone();
    assert_eq!(capture_operation, format!("{operation}-capture-1"));
    assert_eq!(alternate_requests[3].0["operation_id"], capture_operation);
    assert_eq!(
        alternate_requests[3].1,
        &format!("{operation}-capture-attempt-1")
    );

    pipeline.handle(
        "alice",
        100,
        Operation::Lookup {
            operation_id: "paged-fallback".into(),
        },
        &mut |command| runtime.send(command),
    );
    let lookup = &runtime.completed.last().unwrap().1;
    assert_eq!(lookup["state"], "running");
    assert_eq!(lookup["capture_provider"], "wgc");

    pipeline.handle(
        "alice",
        101,
        Operation::Close { stream: 1 },
        &mut |command| runtime.send(command),
    );
    tick(&mut pipeline, &mut runtime, &mut plane, 8);
    assert!(pipeline.streams.is_empty());
    assert!(runtime.commands.iter().any(|command| matches!(
        command,
        Command::Request { service, payload, .. }
            if service == CaptureProvider::Wgc.service()
                && payload["action"] == "lookup"
                && payload["operation_id"] == capture_operation
    )));
    assert!(runtime.commands.iter().any(|command| matches!(
        command,
        Command::Request { service, payload, .. }
            if service == CaptureProvider::Wgc.service()
                && payload["action"] == "close"
                && payload["stream"] == 41
    )));
    assert!(!runtime.commands.iter().any(|command| matches!(
        command,
        Command::Request { service, payload, .. }
            if service == CaptureProvider::Dxgi.service()
                && matches!(payload["action"].as_str(), Some("lookup" | "close"))
    )));
}

#[test]
fn lost_later_fallback_page_settles_before_any_alternate_open() {
    let dxgi_id = format!("00000000:00000001/{}", r"\\.\DISPLAY1");
    let (mut pipeline, mut runtime, mut plane) =
        setup_with_providers([CaptureProvider::Dxgi, CaptureProvider::Wgc].into());
    runtime
        .capture_open_errors
        .insert(CaptureProvider::Dxgi, "unsupported_platform");
    runtime.capture_page_size = Some(1);
    runtime.capture_outputs.insert(
        CaptureProvider::Wgc,
        [r"\\.\DISPLAY0", r"\\.\DISPLAY1"]
            .into_iter()
            .map(|id| capture_output(id, id))
            .collect(),
    );

    pipeline.handle(
        "alice",
        99,
        canonical_open("auto", CaptureProvider::Dxgi, &dxgi_id),
        &mut |command| runtime.send(command),
    );
    for _ in 0..12 {
        if runtime.commands.iter().any(|command| {
            matches!(
                command,
                Command::Request { service, payload, .. }
                    if service == CaptureProvider::Wgc.service()
                        && payload["action"] == "enumerate"
                        && payload["offset"] == 1
            )
        }) {
            break;
        }
        tick(&mut pipeline, &mut runtime, &mut plane, 1);
    }
    assert!(runtime.commands.iter().any(|command| matches!(
        command,
        Command::Request { service, payload, .. }
            if service == CaptureProvider::Wgc.service()
                && payload["action"] == "enumerate"
                && payload["offset"] == 1
    )));
    runtime.lose_result = true;
    tick(&mut pipeline, &mut runtime, &mut plane, 12);

    assert!(pipeline.streams.is_empty());
    assert_eq!(pipeline.recent[0].1["error"], "request_failed");
    assert!(
        runtime
            .commands
            .iter()
            .any(|command| matches!(command, Command::Cancel { .. }))
    );
    assert!(!runtime.commands.iter().any(|command| matches!(
        command,
        Command::Request { service, payload, .. }
            if service == CaptureProvider::Wgc.service() && payload["action"] == "open"
    )));
}

#[test]
fn auto_fallback_rejects_matches_split_across_pages() {
    let wgc_id = r"\\.\DISPLAY1";
    let first = format!("00000000:00000001/{wgc_id}");
    let second = format!("00000000:00000002/{wgc_id}");
    let providers = [CaptureProvider::Dxgi, CaptureProvider::Wgc].into();
    let (mut pipeline, mut runtime, mut plane) = setup_with_providers(providers);
    runtime
        .capture_open_errors
        .insert(CaptureProvider::Wgc, "unsupported_platform");
    runtime.capture_page_size = Some(1);
    runtime.capture_outputs.insert(
        CaptureProvider::Dxgi,
        vec![
            capture_output(&first, wgc_id),
            capture_output(&second, wgc_id),
        ],
    );

    pipeline.handle(
        "alice",
        99,
        canonical_open("auto", CaptureProvider::Wgc, wgc_id),
        &mut |command| runtime.send(command),
    );
    tick(&mut pipeline, &mut runtime, &mut plane, 18);

    assert!(pipeline.streams.is_empty());
    assert_eq!(pipeline.recent[0].1["error"], "unsupported_platform");
    assert!(!runtime.commands.iter().any(|command| matches!(
        command,
        Command::Request { service, payload, .. }
            if service == CaptureProvider::Dxgi.service() && payload["action"] == "open"
    )));
}

#[test]
fn malformed_fallback_pages_end_parent_without_opening_another_capture() {
    let monitor = r"\\.\DISPLAY1";
    let target = format!("00000000:00000001/{monitor}");
    let output = capture_output(&target, monitor);
    let token = "a".repeat(64);
    let malformed_pages = [
        json!({"ok":true}),
        json!({"ok":true,"outputs":{}}),
        json!({"ok":true,"outputs":[output],"next_offset":1,"enumeration_id":""}),
        json!({"ok":true,"outputs":[output],"next_offset":0,"enumeration_id":token}),
        json!({"ok":true,"outputs":[output],"next_offset":2,"enumeration_id":token}),
        json!({"ok":true,"outputs":[],"next_offset":1,"enumeration_id":token}),
        json!({"ok":true,"outputs":[output,output],"next_offset":2,"enumeration_id":token}),
    ];
    for page in malformed_pages {
        let (mut pipeline, mut runtime, mut plane) =
            setup_with_providers([CaptureProvider::Dxgi, CaptureProvider::Wgc].into());
        runtime
            .capture_open_errors
            .insert(CaptureProvider::Wgc, "unsupported_platform");
        runtime.capture_enumeration_override = Some(page.clone());
        pipeline.handle(
            "alice",
            99,
            canonical_open("auto", CaptureProvider::Wgc, monitor),
            &mut |command| runtime.send(command),
        );
        tick(&mut pipeline, &mut runtime, &mut plane, 20);

        assert!(pipeline.streams.is_empty(), "page: {page}");
        assert!(runtime.ended.contains(&99), "page: {page}");
        assert_eq!(runtime.open_effects, 1, "page: {page}");
        assert_eq!(pipeline.recent[0].1["error"], "unsupported_platform");
    }
}

#[test]
fn auto_fallback_rejects_hotplug_that_shifts_offset_paging() {
    let wgc_id = r"\\.\DISPLAY1";
    let id = |adapter: u32, device: &str| format!("00000000:{adapter:08x}/{device}");
    let first = capture_output(&id(1, r"\\.\DISPLAY0"), r"\\.\DISPLAY0");
    let match_one = capture_output(&id(2, wgc_id), wgc_id);
    let match_two = capture_output(&id(3, wgc_id), wgc_id);
    let last = capture_output(&id(4, r"\\.\DISPLAY2"), r"\\.\DISPLAY2");
    let providers = [CaptureProvider::Dxgi, CaptureProvider::Wgc].into();
    let (mut pipeline, mut runtime, mut plane) = setup_with_providers(providers);
    runtime
        .capture_open_errors
        .insert(CaptureProvider::Wgc, "unsupported_platform");
    runtime.capture_page_size = Some(1);
    runtime.capture_outputs.insert(
        CaptureProvider::Dxgi,
        vec![first, match_one.clone(), match_two.clone(), last.clone()],
    );
    // The first output disappears between pages. Offset 1 now points past
    // match_one; IDs still ascend, so only the full-list token catches it.
    runtime.capture_outputs_after_first_page = Some(vec![match_one, match_two, last]);

    pipeline.handle(
        "alice",
        99,
        canonical_open("auto", CaptureProvider::Wgc, wgc_id),
        &mut |command| runtime.send(command),
    );
    tick(&mut pipeline, &mut runtime, &mut plane, 18);

    assert!(pipeline.streams.is_empty());
    assert_eq!(pipeline.recent[0].1["error"], "unsupported_platform");
    assert!(!runtime.commands.iter().any(|command| matches!(
        command,
        Command::Request { service, payload, .. }
            if service == CaptureProvider::Dxgi.service() && payload["action"] == "open"
    )));
}

#[test]
fn canonical_auto_maps_wgc_device_name_to_unique_dxgi_identity() {
    let wgc_id = r"\\.\DISPLAY1";
    let dxgi_id = format!("00000000:00000001/{wgc_id}");
    let providers = [CaptureProvider::Dxgi, CaptureProvider::Wgc].into();
    let (mut pipeline, mut runtime, mut plane) = setup_with_providers(providers);
    runtime
        .capture_open_errors
        .insert(CaptureProvider::Wgc, "unsupported_platform");
    runtime.capture_outputs.insert(
        CaptureProvider::Dxgi,
        vec![capture_output(&dxgi_id, wgc_id)],
    );

    pipeline.handle(
        "alice",
        99,
        canonical_open("", CaptureProvider::Wgc, wgc_id),
        &mut |command| runtime.send(command),
    );
    tick(&mut pipeline, &mut runtime, &mut plane, 12);

    assert!(matches!(pipeline.streams[&1].stage, Stage::Running));
    assert_eq!(pipeline.streams[&1].provider, CaptureProvider::Dxgi);
    assert_eq!(runtime.completed[0].1["output"], wgc_id);
    assert_eq!(runtime.completed[0].1["capture_provider"], "dxgi");
    assert!(runtime.commands.iter().any(|command| matches!(
        command,
        Command::Request { service, payload, .. }
            if service == CaptureProvider::Dxgi.service()
                && payload["action"] == "open"
                && payload["output"] == dxgi_id
    )));
}

#[test]
fn auto_retry_requires_clean_provider_rejection_and_allowlisted_candidate() {
    let providers: BTreeSet<CaptureProvider> = [CaptureProvider::Dxgi, CaptureProvider::Wgc].into();
    for code in [
        "permission_denied",
        "resource_exhausted",
        "invalid_request",
        "backend_error",
    ] {
        let (mut pipeline, mut runtime, mut plane) = setup_with_providers(providers.clone());
        runtime
            .capture_open_errors
            .insert(CaptureProvider::Dxgi, code);
        pipeline.handle(
            "alice",
            99,
            canonical_open("auto", CaptureProvider::Dxgi, "LUID/display-1"),
            &mut |command| runtime.send(command),
        );
        tick(&mut pipeline, &mut runtime, &mut plane, 12);
        assert_eq!(runtime.open_effects, 1, "error {code}");
        assert!(
            !runtime.commands.iter().any(|command| matches!(
                command,
                Command::Request { service, payload, .. }
                    if service == CaptureProvider::Wgc.service()
                        && matches!(payload["action"].as_str(), Some("open" | "enumerate"))
            )),
            "error {code}"
        );
    }

    let (mut pipeline, mut runtime, mut plane) = setup();
    runtime
        .capture_open_errors
        .insert(CaptureProvider::Dxgi, "unsupported_platform");
    pipeline.handle(
        "alice",
        99,
        canonical_open("auto", CaptureProvider::Dxgi, "LUID/display-1"),
        &mut |command| runtime.send(command),
    );
    tick(&mut pipeline, &mut runtime, &mut plane, 8);
    assert_eq!(runtime.open_effects, 1);
    assert!(!runtime.commands.iter().any(|command| matches!(
        command,
        Command::Request { service, .. } if service == CaptureProvider::Wgc.service()
    )));

    let (mut pipeline, mut runtime, mut plane) = setup_with_providers(providers);
    runtime
        .capture_admission_errors
        .insert(CaptureProvider::Dxgi, "permission_denied");
    pipeline.handle(
        "alice",
        99,
        canonical_open("auto", CaptureProvider::Dxgi, "LUID/display-1"),
        &mut |command| runtime.send(command),
    );
    tick(&mut pipeline, &mut runtime, &mut plane, 8);
    assert_eq!(runtime.open_effects, 0);
    assert!(!runtime.commands.iter().any(|command| matches!(
        command,
        Command::Request { service, .. } if service == CaptureProvider::Wgc.service()
    )));
}

#[test]
fn clean_unavailable_admission_retries_but_uncertain_admission_does_not() {
    let dxgi_id = format!("00000000:00000001/{}", r"\\.\DISPLAY1");
    let wgc_id = r"\\.\DISPLAY1";
    let providers: BTreeSet<CaptureProvider> = [CaptureProvider::Dxgi, CaptureProvider::Wgc].into();
    let (mut pipeline, mut runtime, mut plane) = setup_with_providers(providers.clone());
    runtime
        .capture_admission_errors
        .insert(CaptureProvider::Dxgi, "unavailable");
    runtime
        .capture_outputs
        .insert(CaptureProvider::Wgc, vec![capture_output(wgc_id, wgc_id)]);
    pipeline.handle(
        "alice",
        99,
        canonical_open("auto", CaptureProvider::Dxgi, &dxgi_id),
        &mut |command| runtime.send(command),
    );
    tick(&mut pipeline, &mut runtime, &mut plane, 12);
    assert_eq!(pipeline.streams[&1].provider, CaptureProvider::Wgc);
    assert_ne!(
        pipeline.streams[&1].capture_operation,
        pipeline.streams[&1].operation
    );

    let (mut pipeline, mut runtime, mut plane) = setup_with_providers(providers);
    runtime.lose_accept = true;
    pipeline.handle(
        "alice",
        99,
        canonical_open("auto", CaptureProvider::Dxgi, &dxgi_id),
        &mut |command| runtime.send(command),
    );
    tick(&mut pipeline, &mut runtime, &mut plane, 12);
    assert_eq!(runtime.open_effects, 1);
    assert!(!runtime.commands.iter().any(|command| matches!(
        command,
        Command::Request { payload, .. } if payload["action"] == "enumerate"
    )));
}

#[test]
fn ambiguous_candidate_output_keeps_the_original_provider_error() {
    let dxgi_id = format!("00000000:00000001/{}", r"\\.\DISPLAY1");
    let wgc_id = r"\\.\DISPLAY1";
    let providers = [CaptureProvider::Dxgi, CaptureProvider::Wgc].into();
    let (mut pipeline, mut runtime, mut plane) = setup_with_providers(providers);
    runtime
        .capture_open_errors
        .insert(CaptureProvider::Dxgi, "unsupported_platform");
    runtime.capture_outputs.insert(
        CaptureProvider::Wgc,
        vec![
            capture_output(wgc_id, wgc_id),
            capture_output(wgc_id, wgc_id),
        ],
    );

    pipeline.handle(
        "alice",
        99,
        canonical_open("auto", CaptureProvider::Dxgi, &dxgi_id),
        &mut |command| runtime.send(command),
    );
    tick(&mut pipeline, &mut runtime, &mut plane, 12);

    assert!(pipeline.streams.is_empty());
    assert_eq!(pipeline.recent[0].1["error"], "unsupported_platform");
    assert_eq!(runtime.open_effects, 1);
    assert!(!runtime.commands.iter().any(|command| matches!(
        command,
        Command::Request { service, payload, .. }
            if service == CaptureProvider::Wgc.service() && payload["action"] == "open"
    )));
}

#[test]
fn explicit_capture_mode_remains_pinned_after_unsupported_provider_reply() {
    for (mode, bootstrap, expected_provider, constant_rate) in [
        ("ddx", CaptureProvider::Wgc, CaptureProvider::Dxgi, false),
        ("wgc", CaptureProvider::Dxgi, CaptureProvider::Wgc, false),
        ("wgcc", CaptureProvider::Dxgi, CaptureProvider::Wgc, true),
    ] {
        let providers = [CaptureProvider::Dxgi, CaptureProvider::Wgc].into();
        let (mut pipeline, mut runtime, mut plane) = setup_with_providers(providers);
        runtime
            .capture_open_errors
            .insert(expected_provider, "unsupported_platform");
        pipeline.handle(
            "alice",
            99,
            canonical_open(mode, bootstrap, "provider/output"),
            &mut |command| runtime.send(command),
        );
        tick(&mut pipeline, &mut runtime, &mut plane, 8);

        assert_eq!(runtime.open_effects, 1, "mode {mode}");
        assert!(
            !runtime.commands.iter().any(|command| matches!(
                command,
                Command::Request { payload, .. } if payload["action"] == "enumerate"
            )),
            "mode {mode}"
        );
        assert!(
            runtime.commands.iter().any(|command| matches!(
                command,
                Command::Request { service, payload, .. }
                    if service == expected_provider.service()
                        && payload["action"] == "open"
                        && (payload.get("constant_rate").and_then(Value::as_bool) == Some(true))
                            == constant_rate
            )),
            "mode {mode}"
        );
    }
}

#[test]
fn provider_allowlist_controls_native_selection_and_every_cleanup_call() {
    let (mut pipeline, mut runtime, mut plane) = setup();
    let wgc = || match open() {
        Operation::Open {
            output,
            encoder,
            configuration,
            constant_rate,
            wgc_pacing_smoothing,
            minimum_fps_target,
            ..
        } => Operation::Open {
            packet_boundaries: false,
            operation_id: None,
            capture_provider: CaptureProvider::Wgc,
            auto_capture: false,
            constant_rate,
            wgc_pacing_smoothing,
            minimum_fps_target,
            output,
            encoder,
            encoder_provider: None,
            configuration,
        },
        _ => unreachable!(),
    };
    pipeline.handle("alice", 99, wgc(), &mut |command| runtime.send(command));
    assert_eq!(
        runtime.completed.last().unwrap().1["code"],
        "capture_provider_not_allowed"
    );
    assert_eq!(runtime.open_effects, 0);
    pipeline.providers.insert(CaptureProvider::Wgc);
    pipeline.handle("alice", 100, wgc(), &mut |command| runtime.send(command));
    tick(&mut pipeline, &mut runtime, &mut plane, 5);
    assert_eq!(plane.inputs.last().unwrap().0, CaptureProvider::Wgc);
    pipeline.handle(
        "alice",
        101,
        Operation::Close { stream: 1 },
        &mut |command| runtime.send(command),
    );
    tick(&mut pipeline, &mut runtime, &mut plane, 8);
    assert!(pipeline.streams.is_empty());
    assert!(
        !runtime
            .commands
            .iter()
            .any(|command| matches!(command,Command::Request {service,..} if service==CAPTURE))
    );
    assert!(runtime.commands.iter().any(|command|matches!(command,Command::Request {service,payload,..} if service==CaptureProvider::Wgc.service() && payload["action"]=="close")));
}

#[test]
fn force_idr_is_owned_and_survives_encoder_backpressure_until_acceptance() {
    let (mut pipeline, mut runtime, mut plane) = setup();
    pipeline.handle("alice", 99, open(), &mut |command| runtime.send(command));
    tick(&mut pipeline, &mut runtime, &mut plane, 4);
    pipeline.handle(
        "bob",
        100,
        Operation::ForceIdr { stream: 1 },
        &mut |command| runtime.send(command),
    );
    assert_eq!(runtime.completed.last().unwrap().1["code"], "not_found");
    assert!(!pipeline.streams[&1].force_idr);
    pipeline.handle(
        "alice",
        101,
        Operation::ForceIdr { stream: 1 },
        &mut |command| runtime.send(command),
    );
    plane.dropped = true;
    tick(&mut pipeline, &mut runtime, &mut plane, 1);
    assert!(pipeline.streams[&1].force_idr);
    assert!(plane.inputs.last().unwrap().2);
    plane.dropped = false;
    pipeline.streams.get_mut(&1).unwrap().next_frame = Instant::now();
    tick(&mut pipeline, &mut runtime, &mut plane, 1);
    assert!(!pipeline.streams[&1].force_idr);
    assert!(plane.inputs.last().unwrap().2);
}

#[test]
fn rejected_forced_keyframe_closes_both_providers_and_reports_failure() {
    use amaterasu_media::{EncodedPacket, MEDIA_CLOSED, PacketSink};
    use amaterasu_module_sdk::abi::{STATUS_OK, Status};

    unsafe extern "C" fn accept(_: *mut std::ffi::c_void, _: *const EncodedPacket) -> Status {
        STATUS_OK
    }

    let (mut pipeline, mut runtime, mut plane) = setup();
    pipeline.handle("alice", 99, open(), &mut |command| runtime.send(command));
    tick(&mut pipeline, &mut runtime, &mut plane, 4);
    pipeline.handle(
        "alice",
        100,
        Operation::ForceIdr { stream: 1 },
        &mut |command| runtime.send(command),
    );
    assert_eq!(
        runtime.completed.last().unwrap().1["force_idr_pending"],
        true
    );
    assert!(
        runtime
            .completed
            .last()
            .unwrap()
            .1
            .get("keyframe")
            .is_none()
    );

    pipeline.streams.get_mut(&1).unwrap().next_frame = Instant::now();
    tick(&mut pipeline, &mut runtime, &mut plane, 1);
    assert!(plane.inputs.last().unwrap().2);
    assert!(!pipeline.streams[&1].force_idr);

    // The encoder can accept the forced input, then reject its non-IDR output
    // during a later receive. No successful keyframe is promised to the caller.
    plane.failure_code = Some("encoder_failed");
    pipeline.streams.get_mut(&1).unwrap().next_frame = Instant::now();
    tick(&mut pipeline, &mut runtime, &mut plane, 1);
    assert_eq!(pipeline.streams[&1].stage as u8, Stage::FindEncoder as u8);
    assert_eq!(
        unsafe {
            pipeline.queues.lock().unwrap().receive(
                "alice",
                1,
                PacketSink {
                    context: std::ptr::null_mut(),
                    write: accept,
                },
            )
        },
        MEDIA_CLOSED
    );

    tick(&mut pipeline, &mut runtime, &mut plane, 8);
    assert!(pipeline.streams.is_empty());
    assert_eq!(pipeline.recent[0].1["state"], "failed");
    assert_eq!(pipeline.recent[0].1["error"], "encoder_failed");
    assert_eq!(
        runtime
            .commands
            .iter()
            .filter(|command| matches!(command,
                Command::Request {service, payload, parent: None, ..}
                    if service == ENCODE && payload["action"] == "close" && payload["session_id"] == 51
            ))
            .count(),
        1
    );
    assert_eq!(
        runtime
            .commands
            .iter()
            .filter(|command| matches!(command,
                Command::Request {service, payload, parent: None, ..}
                    if service == CAPTURE && payload["action"] == "close" && payload["stream"] == 41
            ))
            .count(),
        1
    );
}

#[test]
fn minimum_fps_repeats_above_capture_rate_on_independent_ticks() {
    let (mut pipeline, mut runtime, mut plane) = setup();
    let mut request = open();
    let Operation::Open {
        minimum_fps_target,
        configuration,
        ..
    } = &mut request
    else {
        unreachable!();
    };
    *minimum_fps_target = 120.0;
    configuration.width = 16;
    configuration.height = 16;
    configuration.fps = 30;
    configuration.bitrate = 100_000;
    pipeline.handle("alice", 99, request, &mut |command| runtime.send(command));
    tick(&mut pipeline, &mut runtime, &mut plane, 4);
    tick(&mut pipeline, &mut runtime, &mut plane, 1);

    let now = Instant::now();
    let stream = pipeline.streams.get_mut(&1).unwrap();
    assert!(stream.last_pixels.is_some());
    assert_eq!(stream.configuration.fps, 30);
    stream.last_output_at = Some(now - Duration::from_millis(15));
    stream.last_repeat_attempt_at = None;
    stream.next_frame = now + Duration::from_secs(30);
    let sequence_before_repeat = stream.last_output_sequence;
    assert!(stream.repeat_due(now));

    tick(&mut pipeline, &mut runtime, &mut plane, 1);
    let input = plane.inputs.last().unwrap();
    assert!(!input.1, "capture polling stays at the negotiated 30 FPS");
    assert!(input.3, "the independent 120 FPS idle target is due");
    assert!(input.4, "repeats use the owned accepted frame");
    assert_eq!(
        pipeline.streams[&1].last_output_sequence,
        sequence_before_repeat + 1
    );

    let stream = &pipeline.streams[&1];
    let accepted_at = stream.last_output_at.unwrap();
    assert!(!stream.repeat_due(accepted_at + Duration::from_millis(8)));
    assert!(stream.repeat_due(accepted_at + Duration::from_millis(9)));

    let stream = pipeline.streams.get_mut(&1).unwrap();
    stream.minimum_fps_target = 0.0;
    assert!(!stream.repeat_due(accepted_at + Duration::from_millis(33)));
    assert!(stream.repeat_due(accepted_at + Duration::from_millis(34)));
}

#[test]
fn accepted_fresh_capture_suppresses_a_due_repeat_on_the_same_tick() {
    let (mut pipeline, mut runtime, mut plane) = setup();
    let mut request = open();
    let Operation::Open {
        capture_provider,
        constant_rate,
        minimum_fps_target,
        configuration,
        ..
    } = &mut request
    else {
        unreachable!();
    };
    *capture_provider = CaptureProvider::Wgc;
    *constant_rate = true;
    pipeline.providers.insert(CaptureProvider::Wgc);
    *minimum_fps_target = 120.0;
    configuration.width = 16;
    configuration.height = 16;
    configuration.fps = 30;
    configuration.bitrate = 100_000;
    pipeline.handle("alice", 99, request, &mut |command| runtime.send(command));
    tick(&mut pipeline, &mut runtime, &mut plane, 5);

    let stream = pipeline.streams.get_mut(&1).unwrap();
    let previous_sequence = stream.last_output_sequence;
    let previous_submitted = stream.submitted;
    stream.last_output_at = Some(Instant::now() - Duration::from_millis(15));
    stream.next_frame = Instant::now();
    assert!(stream.repeat_due(Instant::now()));

    tick(&mut pipeline, &mut runtime, &mut plane, 1);
    let input = plane.inputs.last().unwrap();
    assert!(input.1, "capture is due");
    assert!(input.3, "the idle target is also due");
    let stream = &pipeline.streams[&1];
    assert_eq!(stream.last_output_sequence, previous_sequence + 1);
    assert_eq!(stream.submitted, previous_submitted + 1);
    assert!(stream.last_repeat_attempt_at.is_none());
}

#[test]
fn capture_error_discards_the_repeat_cache_before_cleanup() {
    let (mut pipeline, mut runtime, mut plane) = setup();
    let mut request = open();
    let Operation::Open { configuration, .. } = &mut request else {
        unreachable!();
    };
    configuration.width = 16;
    configuration.height = 16;
    configuration.fps = 30;
    configuration.bitrate = 100_000;
    pipeline.handle("alice", 99, request, &mut |command| runtime.send(command));
    tick(&mut pipeline, &mut runtime, &mut plane, 5);
    assert!(pipeline.streams[&1].last_pixels.is_some());

    plane.fail = true;
    pipeline.streams.get_mut(&1).unwrap().next_frame = Instant::now();
    tick(&mut pipeline, &mut runtime, &mut plane, 1);

    assert_eq!(pipeline.streams[&1].stage as u8, Stage::FindEncoder as u8);
    assert!(pipeline.streams[&1].last_pixels.is_none());
    assert!(pipeline.streams[&1].last_output_at.is_none());
}

#[test]
fn drain_stops_capture_preserves_rejected_eos_and_cleans_after_acceptance() {
    use amaterasu_media::{CODEC_H264, EncodedPacket, FLAG_END_OF_STREAM, MEDIA_BUSY, PacketSink};
    use amaterasu_module_sdk::abi::{STATUS_OK, Status};
    unsafe extern "C" fn reject(_: *mut std::ffi::c_void, _: *const EncodedPacket) -> Status {
        MEDIA_BUSY
    }
    unsafe extern "C" fn accept(_: *mut std::ffi::c_void, packet: *const EncodedPacket) -> Status {
        assert_eq!(unsafe { (*packet).flags }, FLAG_END_OF_STREAM);
        STATUS_OK
    }
    let (mut pipeline, mut runtime, mut plane) = setup();
    pipeline.handle("alice", 99, open(), &mut |command| runtime.send(command));
    tick(&mut pipeline, &mut runtime, &mut plane, 4);
    pipeline.handle("bob", 100, Operation::Drain { stream: 1 }, &mut |command| {
        runtime.send(command)
    });
    assert_eq!(runtime.completed.last().unwrap().1["code"], "not_found");
    pipeline.handle(
        "alice",
        101,
        Operation::Drain { stream: 1 },
        &mut |command| runtime.send(command),
    );
    tick(&mut pipeline, &mut runtime, &mut plane, 3);
    assert_eq!(plane.drains, 1);
    assert!(
        plane
            .inputs
            .iter()
            .all(|(_, capture, force, ..)| !*capture && !*force)
    );
    assert!(pipeline.streams[&1].capture.is_none());
    pipeline.handle(
        "alice",
        102,
        Operation::Drain { stream: 1 },
        &mut |command| runtime.send(command),
    );
    let eos = EncodedPacket {
        codec: CODEC_H264,
        flags: FLAG_END_OF_STREAM,
        data: std::ptr::null(),
        len: 0,
        timestamp_us: 0,
        sequence: 0,
    };
    assert_eq!(
        unsafe { pipeline.queues.lock().unwrap().push(1, &eos) },
        STATUS_OK
    );
    assert_eq!(
        unsafe {
            pipeline.queues.lock().unwrap().receive(
                "alice",
                1,
                PacketSink {
                    context: std::ptr::null_mut(),
                    write: reject,
                },
            )
        },
        MEDIA_BUSY
    );
    let before_wait = plane.calls;
    tick(&mut pipeline, &mut runtime, &mut plane, 2);
    assert_eq!(plane.calls, before_wait);
    assert_eq!(pipeline.streams[&1].stage as u8, Stage::Draining as u8);
    assert_eq!(plane.drains, 1);
    assert_eq!(
        unsafe {
            pipeline.queues.lock().unwrap().receive(
                "alice",
                1,
                PacketSink {
                    context: std::ptr::null_mut(),
                    write: accept,
                },
            )
        },
        STATUS_OK
    );
    tick(&mut pipeline, &mut runtime, &mut plane, 8);
    assert!(pipeline.streams.is_empty());
    assert!(pipeline.recent.is_empty());
}

#[test]
fn drain_timeout_settles_pending_capture_close_and_reports_failure_after_cleanup() {
    let (mut pipeline, mut runtime, mut plane) = setup();
    pipeline.handle("alice", 99, open(), &mut |command| runtime.send(command));
    tick(&mut pipeline, &mut runtime, &mut plane, 4);
    pipeline.handle(
        "alice",
        100,
        Operation::Drain { stream: 1 },
        &mut |command| runtime.send(command),
    );
    tick(&mut pipeline, &mut runtime, &mut plane, 1);
    output::expire(pipeline.streams.get_mut(&1).unwrap());
    runtime.release_failures = 3;
    tick(&mut pipeline, &mut runtime, &mut plane, 3);
    assert_eq!(plane.drains, 0);
    assert!(pipeline.streams[&1].unsettled.is_some());
    assert!(!runtime.commands.iter().any(
        |command| matches!(command,Command::Request {payload,..} if payload["action"]=="lookup")
    ));
    tick(&mut pipeline, &mut runtime, &mut plane, 8);
    assert!(pipeline.streams.is_empty());

    let (mut pipeline, mut runtime, mut plane) = setup();
    pipeline.handle("alice", 99, open(), &mut |command| runtime.send(command));
    tick(&mut pipeline, &mut runtime, &mut plane, 4);
    pipeline.handle(
        "alice",
        100,
        Operation::Drain { stream: 1 },
        &mut |command| runtime.send(command),
    );
    output::expire(pipeline.streams.get_mut(&1).unwrap());
    tick(&mut pipeline, &mut runtime, &mut plane, 8);
    assert!(pipeline.streams.is_empty());
    assert_eq!(pipeline.recent[0].1["error"], "drain_timeout");
    pipeline.handle(
        "bob",
        101,
        Operation::Status { stream: None },
        &mut |command| runtime.send(command),
    );
    assert_eq!(runtime.completed.last().unwrap().1["streams"], json!([]));
}

#[test]
fn native_drain_error_is_visible_after_resource_cleanup() {
    let (mut pipeline, mut runtime, mut plane) = setup();
    pipeline.handle("alice", 99, open(), &mut |command| runtime.send(command));
    tick(&mut pipeline, &mut runtime, &mut plane, 4);
    pipeline.handle(
        "alice",
        100,
        Operation::Drain { stream: 1 },
        &mut |command| runtime.send(command),
    );
    tick(&mut pipeline, &mut runtime, &mut plane, 2);
    plane.fail = true;
    tick(&mut pipeline, &mut runtime, &mut plane, 8);
    assert!(pipeline.streams.is_empty());
    assert_eq!(pipeline.recent[0].1["error"], "encoder_drain_failed");
    assert_eq!(plane.drains, 1);
}

#[test]
fn pipewire_sentinel_delegates_restoration_to_the_authorized_provider() {
    let (mut pipeline, mut runtime, mut plane) =
        setup_with_providers([CaptureProvider::Pipewire].into());
    pipeline.handle(
        "alice",
        91,
        canonical_open(
            "",
            CaptureProvider::Pipewire,
            "portal-selected-session-source",
        ),
        &mut |command| runtime.send(command),
    );
    tick(&mut pipeline, &mut runtime, &mut plane, 4);
    assert!(runtime.commands.iter().any(|command| matches!(
        command,
        Command::Request { service, payload, .. } if service == CaptureProvider::Pipewire.service() && payload["action"] == "open" && payload["output"] == "portal-selected-session-source"
    )));
}

#[test]
fn pipewire_selection_flows_into_the_capture_and_encoder_stages() {
    let (mut pipeline, mut runtime, mut plane) =
        setup_with_providers([CaptureProvider::Pipewire].into());
    pipeline.handle(
        "amaterasu.management",
        90,
        Operation::SelectPortalSource {
            source_type: crate::model::PortalSourceType::Monitor,
            operation_id: "desktop-pick".into(),
        },
        &mut |command| runtime.send(command),
    );
    pipeline.tick(&mut plane, &mut |command| runtime.send(command));
    assert_eq!(
        runtime.completed.last().unwrap().1["selection_state"],
        "ready"
    );
    assert_eq!(
        runtime.completed.last().unwrap().1["output"].get("pipewire_node"),
        None
    );

    pipeline.handle(
        "amaterasu.stream-session",
        91,
        canonical_open(
            "",
            CaptureProvider::Pipewire,
            "portal-selected-session-source",
        ),
        &mut |command| runtime.send(command),
    );
    tick(&mut pipeline, &mut runtime, &mut plane, 5);
    assert_eq!(pipeline.streams[&1].stage as u8, Stage::Running as u8);
    assert!(runtime.commands.iter().any(|command| matches!(
        command,
        Command::Request { service, payload, .. }
            if service == CaptureProvider::Pipewire.service()
                && payload["action"] == "open"
                && payload["output"] == "portal-selected-session-source"
    )));
    assert!(runtime.commands.iter().any(|command| matches!(
        command,
        Command::Request { service, payload, .. }
            if service == ENCODE && payload["action"] == "open"
    )));
    assert_eq!(plane.inputs.last().unwrap().0, CaptureProvider::Pipewire);
}

#[test]
fn unavailable_software_h264_fails_video_open_with_a_specific_error() {
    let (mut pipeline, mut runtime, mut plane) = setup();
    runtime.encoder_open_error = Some("x264_feature_disabled");
    pipeline.handle("alice", 99, open(), &mut |command| runtime.send(command));
    tick(&mut pipeline, &mut runtime, &mut plane, 12);
    assert!(pipeline.streams.is_empty());
    assert_eq!(pipeline.recent[0].1["error"], "h264_encoder_unavailable");
}

#[test]
fn numeric_encoder_selection_resolves_registry_before_opening_capture() {
    let (mut pipeline, mut runtime, mut plane) = setup();
    let mut request = open();
    let Operation::Open { encoder, .. } = &mut request else {
        unreachable!();
    };
    *encoder = EncoderSelection::Index(0);
    pipeline.handle("alice", 99, request, &mut |command| runtime.send(command));

    tick(&mut pipeline, &mut runtime, &mut plane, 1);
    assert!(matches!(
        runtime
            .commands
            .iter()
            .find(|command| matches!(command, Command::Request { .. })),
        Some(Command::Request { service, payload, .. })
            if service == ENCODE && payload["action"] == "enumerate"
    ));
    assert!(!runtime.commands.iter().any(|command| matches!(
        command,
        Command::Request { service, payload, .. }
            if service == CaptureProvider::Dxgi.service() && payload["action"] == "open"
    )));

    tick(&mut pipeline, &mut runtime, &mut plane, 6);
    assert!(runtime.commands.iter().any(|command| matches!(
        command,
        Command::Request { service, payload, .. }
            if service == CaptureProvider::Dxgi.service() && payload["action"] == "open"
    )));
    assert!(runtime.commands.iter().any(|command| matches!(
        command,
        Command::Request { service, payload, .. }
            if service == ENCODE && payload["action"] == "open"
                && payload["encoder"]["clsid"] == encoder_identity().clsid
    )));
}

#[test]
fn auto_encoder_selection_prefers_hardware_and_invalid_index_fails_before_capture() {
    let (mut pipeline, mut runtime, mut plane) = setup();
    runtime.encoder_enumeration_override = Some(json!({
        "ok":true,"enabled":true,"encoders":[
            {"identity":{"clsid":"software","hardware_url":null,"friendly_name":"Software"},"name":"Software","codec":"h264","hardware":false,"vendor_id":null},
            {"identity":{"clsid":"hardware","hardware_url":"test://hardware","friendly_name":"Hardware"},"name":"Hardware","codec":"h264","hardware":true,"vendor_id":null}
        ]
    }));
    let mut request = open();
    let Operation::Open { encoder, .. } = &mut request else {
        unreachable!();
    };
    *encoder = EncoderSelection::Backend(EncoderBackend::Auto);
    pipeline.handle("alice", 99, request, &mut |command| runtime.send(command));
    tick(&mut pipeline, &mut runtime, &mut plane, 8);
    assert!(runtime.commands.iter().any(|command| matches!(
        command,
        Command::Request { service, payload, .. }
            if service == ENCODE && payload["action"] == "open"
                && payload["encoder"]["clsid"] == "hardware"
    )));

    let (mut pipeline, mut runtime, mut plane) = setup();
    let mut request = open();
    let Operation::Open { encoder, .. } = &mut request else {
        unreachable!();
    };
    *encoder = EncoderSelection::Index(1);
    pipeline.handle("alice", 100, request, &mut |command| runtime.send(command));
    tick(&mut pipeline, &mut runtime, &mut plane, 8);
    assert_eq!(
        pipeline.recent.back().unwrap().1["error"],
        "encoder_unavailable"
    );
    assert!(!runtime.commands.iter().any(|command| matches!(
        command,
        Command::Request { service, payload, .. }
            if service == CaptureProvider::Dxgi.service() && payload["action"] == "open"
    )));
}

#[test]
fn auto_retries_confirmed_nvenc_open_failure_with_distinct_x264_operation() {
    let (mut pipeline, mut runtime, mut plane) = setup();
    runtime.encoder_enumeration_override = Some(json!({
        "ok": true, "enabled": true, "encoders": [
            {"identity":{"clsid":LINUX_FFMPEG_NVENC_ID,"hardware_url":"ffmpeg://h264_nvenc","friendly_name":"NVENC"},"name":"NVENC","codec":"h264","hardware":true},
            {"identity":{"clsid":SOFTWARE_ENCODER_ID,"hardware_url":null,"friendly_name":"x264"},"name":"x264","codec":"h264","hardware":false}
        ]
    }));
    runtime.encoder_open_error_once = Some("nvenc_device_unavailable");
    let mut request = open();
    let Operation::Open { encoder, .. } = &mut request else {
        unreachable!();
    };
    *encoder = EncoderSelection::Backend(EncoderBackend::Auto);
    pipeline.handle("alice", 99, request, &mut |command| runtime.send(command));
    tick(&mut pipeline, &mut runtime, &mut plane, 12);

    let attempts: Vec<_> = runtime
        .commands
        .iter()
        .filter_map(|command| match command {
            Command::Request {
                service,
                payload,
                operation_id,
                ..
            } if service == ENCODE && payload["action"] == "open" => Some((
                payload["encoder"]["clsid"].as_str().unwrap(),
                operation_id.as_str(),
            )),
            _ => None,
        })
        .collect();
    assert_eq!(attempts.len(), 2);
    assert_eq!(attempts[0].0, LINUX_FFMPEG_NVENC_ID);
    assert_eq!(attempts[1].0, SOFTWARE_ENCODER_ID);
    assert_ne!(attempts[0].1, attempts[1].1);
    assert!(matches!(pipeline.streams[&1].stage, Stage::Running));

    let (mut pipeline, mut runtime, mut plane) = setup();
    runtime.encoder_enumeration_override = Some(json!({
        "ok": true, "enabled": true, "encoders": [
            {"identity":{"clsid":LINUX_FFMPEG_NVENC_ID,"hardware_url":"ffmpeg://h264_nvenc","friendly_name":"NVENC"},"name":"NVENC","codec":"h264","hardware":true},
            {"identity":{"clsid":SOFTWARE_ENCODER_ID,"hardware_url":null,"friendly_name":"x264"},"name":"x264","codec":"h264","hardware":false}
        ]
    }));
    runtime.encoder_open_error_once = Some("nvenc_device_unavailable");
    let mut request = open();
    let Operation::Open { encoder, .. } = &mut request else {
        unreachable!();
    };
    *encoder = EncoderSelection::Index(0);
    pipeline.handle("alice", 99, request, &mut |command| runtime.send(command));
    tick(&mut pipeline, &mut runtime, &mut plane, 30);
    assert!(pipeline.streams.is_empty());
    assert_eq!(runtime.commands.iter().filter(|command| matches!(command,
        Command::Request { service, payload, .. } if service == ENCODE && payload["action"] == "open"
    )).count(), 1);

    let (mut pipeline, mut runtime, mut plane) = setup();
    runtime.encoder_enumeration_override = Some(json!({
        "ok": true, "enabled": true, "encoders": [
            {"identity":{"clsid":LINUX_FFMPEG_NVENC_ID,"hardware_url":"ffmpeg://h264_nvenc","friendly_name":"NVENC"},"name":"NVENC","codec":"h264","hardware":true},
            {"identity":{"clsid":SOFTWARE_ENCODER_ID,"hardware_url":null,"friendly_name":"x264"},"name":"x264","codec":"h264","hardware":false}
        ]
    }));
    runtime.encoder_open_error_once = Some("permission_denied");
    let mut request = open();
    let Operation::Open { encoder, .. } = &mut request else {
        unreachable!();
    };
    *encoder = EncoderSelection::Backend(EncoderBackend::Auto);
    pipeline.handle("alice", 99, request, &mut |command| runtime.send(command));
    tick(&mut pipeline, &mut runtime, &mut plane, 30);
    assert!(pipeline.streams.is_empty());
    assert_eq!(runtime.commands.iter().filter(|command| matches!(command,
        Command::Request { service, payload, .. } if service == ENCODE && payload["action"] == "open"
    )).count(), 1);
}

#[test]
fn auto_retries_only_confirmed_vaapi_open_failure() {
    let enumeration = json!({
        "ok": true, "enabled": true, "encoders": [
            {"identity":{"clsid":LINUX_FFMPEG_VAAPI_ID,"hardware_url":"ffmpeg://h264_vaapi","friendly_name":"VAAPI"},"name":"VAAPI","codec":"h264","hardware":true},
            {"identity":{"clsid":SOFTWARE_ENCODER_ID,"hardware_url":null,"friendly_name":"x264"},"name":"x264","codec":"h264","hardware":false}
        ]
    });
    let (mut pipeline, mut runtime, mut plane) = setup();
    runtime.encoder_enumeration_override = Some(enumeration.clone());
    runtime.encoder_open_error_once = Some("vaapi_device_unavailable");
    let mut request = open();
    let Operation::Open { encoder, .. } = &mut request else {
        unreachable!();
    };
    *encoder = EncoderSelection::Backend(EncoderBackend::Auto);
    pipeline.handle("alice", 99, request, &mut |command| runtime.send(command));
    tick(&mut pipeline, &mut runtime, &mut plane, 12);
    let attempts: Vec<_> = runtime
        .commands
        .iter()
        .filter_map(|command| match command {
            Command::Request {
                service,
                payload,
                operation_id,
                ..
            } if service == ENCODE && payload["action"] == "open" => Some((
                payload["encoder"]["clsid"].as_str().unwrap(),
                operation_id.as_str(),
            )),
            _ => None,
        })
        .collect();
    assert_eq!(attempts.len(), 2);
    assert_eq!(
        (attempts[0].0, attempts[1].0),
        (LINUX_FFMPEG_VAAPI_ID, SOFTWARE_ENCODER_ID)
    );
    assert_ne!(attempts[0].1, attempts[1].1);
    assert!(matches!(pipeline.streams[&1].stage, Stage::Running));

    let (mut pipeline, mut runtime, mut plane) = setup();
    runtime.encoder_enumeration_override = Some(enumeration);
    runtime.encoder_open_error_once = Some("nvenc_device_unavailable");
    let mut request = open();
    let Operation::Open { encoder, .. } = &mut request else {
        unreachable!();
    };
    *encoder = EncoderSelection::Backend(EncoderBackend::Auto);
    pipeline.handle("alice", 99, request, &mut |command| runtime.send(command));
    tick(&mut pipeline, &mut runtime, &mut plane, 30);
    assert!(pipeline.streams.is_empty());
    assert_eq!(
        runtime
            .commands
            .iter()
            .filter(|command| matches!(
                command,
                Command::Request { service, payload, .. }
                    if service == ENCODE && payload["action"] == "open"
            ))
            .count(),
        1
    );
}

#[test]
fn auto_restarts_encoder_once_after_runtime_failure_and_forces_idr() {
    let (mut pipeline, mut runtime, mut plane) = setup();
    runtime.encoder_enumeration_override = Some(json!({
        "ok": true, "enabled": true, "encoders": [
            {"identity":{"clsid":LINUX_FFMPEG_VAAPI_ID,"hardware_url":"ffmpeg://h264_vaapi","friendly_name":"VAAPI"},"name":"VAAPI","codec":"h264","hardware":true},
            {"identity":{"clsid":SOFTWARE_ENCODER_ID,"hardware_url":null,"friendly_name":"x264"},"name":"x264","codec":"h264","hardware":false}
        ]
    }));
    let mut request = open();
    let Operation::Open { encoder, .. } = &mut request else {
        unreachable!();
    };
    *encoder = EncoderSelection::Backend(EncoderBackend::Auto);
    pipeline.handle("alice", 99, request, &mut |command| runtime.send(command));
    tick(&mut pipeline, &mut runtime, &mut plane, 12);
    assert!(matches!(pipeline.streams[&1].stage, Stage::Running));

    plane.failure_code_once = Some("encoder_failed");
    pipeline.streams.get_mut(&1).unwrap().next_frame = Instant::now();
    tick(&mut pipeline, &mut runtime, &mut plane, 1);
    assert!(matches!(
        pipeline.streams[&1].stage,
        Stage::RestartCloseEncoder
    ));

    tick(&mut pipeline, &mut runtime, &mut plane, 4);
    let stream = &pipeline.streams[&1];
    assert!(matches!(stream.stage, Stage::Running));
    assert_eq!(stream.encoder_attempt, 1);
    assert!(stream.force_idr);
    assert_eq!(stream.provider, CaptureProvider::Dxgi);
    tick(&mut pipeline, &mut runtime, &mut plane, 1);
    assert!(plane.inputs.last().unwrap().2);
    assert!(!pipeline.streams[&1].force_idr);

    let encoder_opens: Vec<_> = runtime
        .commands
        .iter()
        .filter_map(|command| match command {
            Command::Request {
                service,
                payload,
                operation_id,
                ..
            } if service == ENCODE && payload["action"] == "open" => Some((
                payload["encoder"]["clsid"].as_str().unwrap(),
                operation_id.as_str(),
            )),
            _ => None,
        })
        .collect();
    assert_eq!(encoder_opens.len(), 2);
    assert_eq!(
        (encoder_opens[0].0, encoder_opens[1].0),
        (LINUX_FFMPEG_VAAPI_ID, SOFTWARE_ENCODER_ID)
    );
    assert_ne!(encoder_opens[0].1, encoder_opens[1].1);
    assert_eq!(
        runtime
            .commands
            .iter()
            .filter(|command| matches!(command,
                Command::Request { service, payload, .. }
                    if service == ENCODE && payload["action"] == "close"
            ))
            .count(),
        1
    );
    assert!(!runtime.commands.iter().any(|command| matches!(command,
        Command::Request { service, payload, .. }
            if service == CAPTURE && payload["action"] == "close"
    )));

    plane.failure_code_once = Some("encoder_failed");
    pipeline.streams.get_mut(&1).unwrap().next_frame = Instant::now();
    tick(&mut pipeline, &mut runtime, &mut plane, 1);
    assert!(matches!(pipeline.streams[&1].stage, Stage::FindEncoder));
    tick(&mut pipeline, &mut runtime, &mut plane, 12);
    assert!(pipeline.streams.is_empty());
    assert_eq!(pipeline.recent[0].1["error"], "encoder_failed");
    assert_eq!(
        runtime
            .commands
            .iter()
            .filter(|command| matches!(command,
                Command::Request { service, payload, .. }
                    if service == ENCODE && payload["action"] == "open"
            ))
            .count(),
        2
    );
}

fn vaapi_and_x264_registry() -> Value {
    json!({
        "ok": true,
        "enabled": true,
        "encoders": [
            {"identity":{"clsid":LINUX_FFMPEG_VAAPI_ID,"hardware_url":"ffmpeg://h264_vaapi","friendly_name":"VAAPI"},"name":"VAAPI","codec":"h264","hardware":true},
            {"identity":{"clsid":SOFTWARE_ENCODER_ID,"hardware_url":null,"friendly_name":"x264"},"name":"x264","codec":"h264","hardware":false}
        ]
    })
}

fn auto_open_request() -> Operation {
    let mut request = open();
    let Operation::Open { encoder, .. } = &mut request else {
        unreachable!();
    };
    *encoder = EncoderSelection::Backend(EncoderBackend::Auto);
    request
}

#[test]
fn runtime_failure_after_preopen_hardware_fallback_does_not_retry_x264() {
    let (mut pipeline, mut runtime, mut plane) = setup();
    runtime.encoder_enumeration_override = Some(vaapi_and_x264_registry());
    runtime.encoder_open_error_once = Some("vaapi_device_unavailable");
    pipeline.handle("alice", 99, auto_open_request(), &mut |command| {
        runtime.send(command)
    });
    tick(&mut pipeline, &mut runtime, &mut plane, 14);

    let stream = &pipeline.streams[&1];
    assert!(matches!(stream.stage, Stage::Running));
    assert_eq!(stream.encoder_attempt, 1);
    assert_eq!(stream.encoder.as_ref().unwrap().clsid, SOFTWARE_ENCODER_ID);

    plane.failure_code_once = Some("encoder_failed");
    pipeline.streams.get_mut(&1).unwrap().next_frame = Instant::now();
    tick(&mut pipeline, &mut runtime, &mut plane, 1);
    assert!(matches!(pipeline.streams[&1].stage, Stage::FindEncoder));
    tick(&mut pipeline, &mut runtime, &mut plane, 14);

    let encoder_opens: Vec<_> = runtime
        .commands
        .iter()
        .filter_map(|command| match command {
            Command::Request {
                service, payload, ..
            } if service == ENCODE && payload["action"] == "open" => {
                Some(payload["encoder"]["clsid"].as_str().unwrap())
            }
            _ => None,
        })
        .collect();
    assert_eq!(encoder_opens, [LINUX_FFMPEG_VAAPI_ID, SOFTWARE_ENCODER_ID]);
    assert!(pipeline.streams.is_empty());
    assert_eq!(pipeline.recent[0].1["error"], "encoder_failed");
    assert_eq!(
        runtime.commands.iter().filter(|command| matches!(command,
            Command::Request { service, payload, .. }
                if service == ENCODE && payload["action"] == "close" && payload["session_id"] == 51
        )).count(),
        1
    );
    assert_eq!(
        runtime
            .commands
            .iter()
            .filter(|command| matches!(command,
                Command::Request { service, payload, .. }
                    if service == CAPTURE && payload["action"] == "close" && payload["stream"] == 41
            ))
            .count(),
        1
    );
}

#[test]
fn failed_old_encoder_close_aborts_fallback_and_cleans_exact_resources() {
    let (mut pipeline, mut runtime, mut plane) = setup();
    runtime.encoder_enumeration_override = Some(vaapi_and_x264_registry());
    pipeline.handle("alice", 99, auto_open_request(), &mut |command| {
        runtime.send(command)
    });
    tick(&mut pipeline, &mut runtime, &mut plane, 12);
    runtime.encoder_close_error_once = Some("hardware_error");

    plane.failure_code_once = Some("encoder_failed");
    pipeline.streams.get_mut(&1).unwrap().next_frame = Instant::now();
    tick(&mut pipeline, &mut runtime, &mut plane, 1);
    tick(&mut pipeline, &mut runtime, &mut plane, 16);

    assert!(pipeline.streams.is_empty());
    assert_eq!(pipeline.recent[0].1["error"], "encoder_restart_failed");
    assert_eq!(
        runtime
            .commands
            .iter()
            .filter(|command| matches!(command,
                Command::Request { service, payload, .. }
                    if service == ENCODE && payload["action"] == "open"
            ))
            .count(),
        1,
        "fallback must not open after the old encoder close failed"
    );
    let encoder_closes: Vec<_> = runtime
        .commands
        .iter()
        .filter_map(|command| match command {
            Command::Request {
                service, payload, ..
            } if service == ENCODE && payload["action"] == "close" => {
                Some(payload["session_id"].as_u64().unwrap())
            }
            _ => None,
        })
        .collect();
    assert_eq!(encoder_closes, [51, 51]);
    assert_eq!(
        runtime
            .commands
            .iter()
            .filter(|command| matches!(command,
                Command::Request { service, payload, .. }
                    if service == CAPTURE && payload["action"] == "close" && payload["stream"] == 41
            ))
            .count(),
        1
    );
}

#[test]
fn x264_open_failure_after_runtime_restart_closes_only_reported_resources() {
    let (mut pipeline, mut runtime, mut plane) = setup();
    runtime.encoder_enumeration_override = Some(vaapi_and_x264_registry());
    pipeline.handle("alice", 99, auto_open_request(), &mut |command| {
        runtime.send(command)
    });
    tick(&mut pipeline, &mut runtime, &mut plane, 12);
    runtime.encoder_open_error_once = Some("x264_runtime_unavailable");

    plane.failure_code_once = Some("encoder_failed");
    pipeline.streams.get_mut(&1).unwrap().next_frame = Instant::now();
    tick(&mut pipeline, &mut runtime, &mut plane, 1);
    tick(&mut pipeline, &mut runtime, &mut plane, 18);

    assert!(pipeline.streams.is_empty());
    assert_eq!(pipeline.recent[0].1["error"], "h264_encoder_unavailable");
    assert_eq!(
        runtime
            .commands
            .iter()
            .filter(|command| matches!(command,
                Command::Request { service, payload, .. }
                    if service == ENCODE && payload["action"] == "open"
            ))
            .count(),
        2
    );
    let encoder_closes: Vec<_> = runtime
        .commands
        .iter()
        .filter_map(|command| match command {
            Command::Request {
                service, payload, ..
            } if service == ENCODE && payload["action"] == "close" => {
                Some(payload["session_id"].as_u64().unwrap())
            }
            _ => None,
        })
        .collect();
    assert_eq!(encoder_closes, [51]);
    assert_eq!(
        runtime
            .commands
            .iter()
            .filter(|command| matches!(command,
                Command::Request { service, payload, .. }
                    if service == CAPTURE && payload["action"] == "close" && payload["stream"] == 41
            ))
            .count(),
        1
    );
}

#[test]
fn runtime_fallback_keeps_queued_packets_ahead_of_forced_x264_idr() {
    use amaterasu_media::{
        CODEC_H264, EncodedPacket, FLAG_END_OF_ACCESS_UNIT, FLAG_KEYFRAME, PacketSink,
    };
    use amaterasu_module_sdk::abi::{STATUS_OK, Status};
    use std::ffi::c_void;

    #[derive(Default)]
    struct Received(Vec<(u64, u64, u32, Vec<u8>)>);

    unsafe extern "C" fn accept_packet(
        context: *mut c_void,
        packet: *const EncodedPacket,
    ) -> Status {
        // SAFETY: the callback context and packet remain valid for this synchronous call.
        let received = unsafe { &mut *context.cast::<Received>() };
        // SAFETY: the queue owns the packet bytes during the callback.
        let packet = unsafe { &*packet };
        // SAFETY: EncodedPacket::bytes validates the borrowed queue allocation.
        let bytes = unsafe { packet.bytes() }.unwrap().to_vec();
        received
            .0
            .push((packet.sequence, packet.timestamp_us, packet.flags, bytes));
        STATUS_OK
    }

    let (mut pipeline, mut runtime, mut plane) = setup();
    runtime.encoder_enumeration_override = Some(vaapi_and_x264_registry());
    pipeline.handle("alice", 99, auto_open_request(), &mut |command| {
        runtime.send(command)
    });
    tick(&mut pipeline, &mut runtime, &mut plane, 12);

    let old_packets = [([0x11], 1, 10), ([0x22], 2, 20)];
    {
        let mut queues = pipeline.queues.lock().unwrap();
        for (bytes, sequence, timestamp_us) in old_packets {
            let packet = EncodedPacket {
                codec: CODEC_H264,
                flags: FLAG_END_OF_ACCESS_UNIT,
                data: bytes.as_ptr(),
                len: bytes.len(),
                timestamp_us,
                sequence,
            };
            // SAFETY: packet data stays alive through the synchronous queue copy.
            assert_eq!(unsafe { queues.push(1, &packet) }, STATUS_OK);
        }
    }
    pipeline.streams.get_mut(&1).unwrap().last_output_sequence = 2;

    plane.failure_code_once = Some("encoder_failed");
    pipeline.streams.get_mut(&1).unwrap().next_frame = Instant::now();
    tick(&mut pipeline, &mut runtime, &mut plane, 1);
    tick(&mut pipeline, &mut runtime, &mut plane, 4);
    assert!(matches!(pipeline.streams[&1].stage, Stage::Running));
    assert!(pipeline.streams[&1].force_idr);

    tick(&mut pipeline, &mut runtime, &mut plane, 1);
    assert_eq!(plane.inputs.last().unwrap().5, 3);
    assert!(
        plane.inputs.last().unwrap().2,
        "fallback frame must request IDR"
    );

    // Reuse the exact tiny Annex B SPS/PPS/IDR fixture used by the pure H.264
    // normalizer fixture; this test never invokes x264 or a hardware encoder.
    let fallback_idr = [
        0, 0, 0, 1, 0x67, 1, 0, 0, 0, 1, 0x68, 2, 0, 0, 0, 1, 0x65, 3,
    ];
    {
        let packet = EncodedPacket {
            codec: CODEC_H264,
            flags: FLAG_END_OF_ACCESS_UNIT | FLAG_KEYFRAME,
            data: fallback_idr.as_ptr(),
            len: fallback_idr.len(),
            timestamp_us: 30,
            sequence: 3,
        };
        let mut queues = pipeline.queues.lock().unwrap();
        // SAFETY: packet data stays alive through the synchronous queue copy.
        assert_eq!(unsafe { queues.push(1, &packet) }, STATUS_OK);
    }

    let mut received = Received::default();
    let sink = PacketSink {
        context: (&mut received as *mut Received).cast(),
        write: accept_packet,
    };
    let origin = pipeline.streams[&1].clock_origin_us;
    let mut queues = pipeline.queues.lock().unwrap();
    for _ in 0..3 {
        // SAFETY: sink and context remain valid through each synchronous receive.
        assert_eq!(unsafe { queues.receive("alice", 1, sink) }, STATUS_OK);
    }
    assert_eq!(
        received.0.iter().map(|packet| packet.0).collect::<Vec<_>>(),
        [1, 2, 3]
    );
    // Packets leave on the host clock: the stream origin plus their offsets.
    assert!(origin > 0);
    assert_eq!(
        received
            .0
            .iter()
            .map(|packet| packet.1 - origin)
            .collect::<Vec<_>>(),
        [10, 20, 30]
    );
    assert_eq!(received.0[0].3, [0x11]);
    assert_eq!(received.0[1].3, [0x22]);
    assert_eq!(received.0[2].2, FLAG_END_OF_ACCESS_UNIT | FLAG_KEYFRAME);
    assert_eq!(received.0[2].3, fallback_idr);
}

mod capture_events;
mod operations;
mod owned_capture;
mod presentation;
mod quiescence;

#[test]
fn portal_capture_keeps_sixty_fps_phase_with_ten_millisecond_ticks() {
    let start = Instant::now();
    let mut deadline = start;
    let mut frames = 0;
    for tick in 0..1000 {
        let now = start + Duration::from_millis(tick * 10);
        if now >= deadline {
            frames += 1;
            deadline = periodic_capture_deadline(deadline, now, 60);
        }
    }
    assert!(
        (599..=601).contains(&frames),
        "captured {frames} frames in ten seconds"
    );
    let stalled = start + Duration::from_secs(20);
    let next = periodic_capture_deadline(deadline, stalled, 60);
    assert!(next > stalled && next - stalled <= Duration::from_secs_f64(1.0 / 60.0));
}

#[test]
fn fractional_capture_deadline_uses_the_exact_millihertz_rate() {
    let start = Instant::now();
    let configuration: crate::model::Configuration = serde_json::from_value(json!({
        "width": 1920,
        "height": 1080,
        "fps": 60,
        "fps_milli": 59_940,
        "bitrate": 5_000_000
    }))
    .unwrap();
    let deadline = next_capture_deadline_for(start, &configuration);
    assert_eq!(
        deadline.duration_since(start),
        Duration::from_nanos(16_683_350)
    );
}

#[test]
fn named_virtual_output_reaches_the_authorized_provider_without_a_portal_selection() {
    let (mut pipeline, mut runtime, mut plane) =
        setup_with_providers([CaptureProvider::Pipewire].into());
    pipeline.handle(
        "amaterasu.stream-session",
        91,
        canonical_open("", CaptureProvider::Pipewire, "kwin:Virtual-2"),
        &mut |command| runtime.send(command),
    );
    tick(&mut pipeline, &mut runtime, &mut plane, 5);
    assert!(runtime.commands.iter().any(|command|matches!(command,Command::Request { service,payload,.. } if service==CaptureProvider::Pipewire.service() && payload["action"]=="open" && payload["output"]=="kwin:Virtual-2")));
    for output in [
        "kwin:HDMI-A-1",
        "kwin:Virtual-0",
        "kwin:Virtual-01",
        "kwin:Virtual-2147483648",
    ] {
        let (mut pipeline, mut runtime, _) =
            setup_with_providers([CaptureProvider::Pipewire].into());
        pipeline.handle(
            "amaterasu.stream-session",
            91,
            canonical_open("", CaptureProvider::Pipewire, output),
            &mut |command| runtime.send(command),
        );
        assert_eq!(
            runtime.completed.last().unwrap().1["code"],
            "portal_source_selection_required"
        );
    }
}

#[test]
fn pipewire_idle_repeats_keep_sixty_fps_phase_on_two_ms_host_ticks() {
    let (mut pipeline, mut runtime, mut plane) = setup();
    pipeline.handle(
        "alice",
        91,
        canonical_open("", CaptureProvider::Dxgi, "LUID/display-1"),
        &mut |command| runtime.send(command),
    );
    tick(&mut pipeline, &mut runtime, &mut plane, 5);
    let stream = pipeline.streams.get_mut(&1).unwrap();
    stream.provider = CaptureProvider::Pipewire;
    stream.minimum_fps_target = 60.0;
    stream.last_pixels = Some(OwnedFrame {
        width: 16,
        height: 16,
        stride: 64,
        format: 1,
        bytes: vec![0; 1024],
    });
    let start = Instant::now();
    stream.record_repeat_deadline(start, false, true);
    let mut frames = 1;
    for millis in (2..10000).step_by(2) {
        let now = start + Duration::from_millis(millis);
        if stream.repeat_due(now) {
            frames += 1;
            stream.record_repeat_deadline(now, true, true);
        }
    }
    assert_eq!(frames, 600, "idle output lost rate to host-tick rounding");
    let stalled = start + Duration::from_secs(20);
    assert!(stream.repeat_due(stalled));
    stream.record_repeat_deadline(stalled, true, true);
    assert!(
        !stream.repeat_due(stalled),
        "missed output slots were replayed as a burst"
    );
}

#[test]
fn auto_retries_confirmed_nvenc_cuda_open_failure_with_x264() {
    let (mut pipeline, mut runtime, mut plane) = setup();
    runtime.encoder_enumeration_override = Some(json!({
        "ok": true, "enabled": true, "encoders": [
            {"identity":{"clsid":"amaterasu.hardware.nvenc-cuda.h264","hardware_url":"pci:0000:01:00.0","friendly_name":"NVENC"},"name":"NVENC","codec":"h264","hardware":true,"inputs":["cpu","dmabuf"]},
            {"identity":{"clsid":SOFTWARE_ENCODER_ID,"hardware_url":null,"friendly_name":"x264"},"name":"x264","codec":"h264","hardware":false}
        ]
    }));
    runtime.encoder_open_error_once = Some("nvenc_cuda_driver_too_old");
    let mut request = open();
    let Operation::Open { encoder, .. } = &mut request else {
        unreachable!();
    };
    *encoder = EncoderSelection::Backend(EncoderBackend::Auto);
    pipeline.handle("alice", 99, request, &mut |command| runtime.send(command));
    tick(&mut pipeline, &mut runtime, &mut plane, 12);

    let attempts: Vec<_> = runtime
        .commands
        .iter()
        .filter_map(|command| match command {
            Command::Request {
                service, payload, ..
            } if service == ENCODE && payload["action"] == "open" => {
                payload["encoder"]["clsid"].as_str().map(str::to_owned)
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        attempts,
        ["amaterasu.hardware.nvenc-cuda.h264", SOFTWARE_ENCODER_ID]
    );
    assert!(matches!(pipeline.streams[&1].stage, Stage::Running));
}

#[test]
fn owned_output_geometry_accepts_any_uniform_kwin_scale() {
    // 3840x2160 at 250%, 2560x1440 at 175% (KWin rounds 1462.86 x 822.86),
    // 1920x1080 at 125%, and unscaled.
    assert!(consistent_output_scale(1536, 864, 3840, 2160));
    assert!(consistent_output_scale(1463, 823, 2560, 1440));
    assert!(consistent_output_scale(1536, 864, 1920, 1080));
    assert!(consistent_output_scale(1920, 1080, 1920, 1080));
    // A resized or reshaped output no longer matches the stream's pixels.
    assert!(!consistent_output_scale(1920, 1200, 3840, 2160));
    assert!(!consistent_output_scale(3840, 2160, 1920, 1080));
    assert!(!consistent_output_scale(0, 864, 3840, 2160));
}

#[test]
fn auto_probes_all_hardware_before_software_and_freezes_the_usable_identity() {
    let (mut pipeline, mut runtime, mut plane) = setup();
    let mut operation = auto_open();
    let Operation::Open { configuration, .. } = &mut operation else {
        unreachable!()
    };
    configuration.sw_preset = Some("ultrafast".into());
    configuration.sw_tune = Some("film,zerolatency".into());
    let frozen_configuration = json!(configuration);
    let software = candidate_description(amaterasu_module_sdk::SOFTWARE_ENCODER_ID, false);
    let first = candidate_description("first-hardware", true);
    let second = candidate_description("second-hardware", true);
    runtime.encoder_enumeration_override = Some(json!({"ok":true,"enabled":true,
        "encoders":[software,first,second]}));
    for candidate in [&first, &second] {
        runtime.encoder_probe_replies.insert(
            candidate["identity"]["clsid"].as_str().unwrap().into(),
            probe_reply(&candidate["identity"], &frozen_configuration, false),
        );
    }
    pipeline.handle("alice", 99, operation, &mut |command| runtime.send(command));
    tick(&mut pipeline, &mut runtime, &mut plane, 18);
    let probes: Vec<_> = runtime
        .commands
        .iter()
        .filter_map(|command| match command {
            Command::Request {
                service, payload, ..
            } if service == ENCODE && payload["action"] == "probe" => Some(payload),
            _ => None,
        })
        .collect();
    assert_eq!(
        probes
            .iter()
            .map(|payload| payload["encoder"]["clsid"].as_str().unwrap())
            .collect::<Vec<_>>(),
        [
            "first-hardware",
            "second-hardware",
            amaterasu_module_sdk::SOFTWARE_ENCODER_ID
        ]
    );
    assert!(
        probes
            .iter()
            .all(|payload| payload["configuration"] == frozen_configuration)
    );
    let stream = &pipeline.streams[&1];
    assert!(stream.stage == Stage::Running);
    assert_eq!(json!(stream.encoder), software["identity"]);
    assert_eq!(json!(stream.requested_encoder), "auto");
    assert_eq!(stream.encoder_probe_attempt, 3);
    assert_eq!(runtime.open_effects, 2);
    let capture_position = runtime.commands.iter().position(|command|
        matches!(command, Command::Request {service,payload,..} if service == CAPTURE && payload["action"] == "open")).unwrap();
    let last_probe_id = runtime
        .operations
        .iter()
        .find(|(operation, _)| operation.ends_with("probe-encoder-3"))
        .unwrap()
        .1;
    let release_position = runtime.commands.iter().position(|command|
        matches!(command, Command::ReleaseResult {request} if request == last_probe_id)).unwrap();
    assert!(release_position < capture_position);
    runtime.encoder_enumeration_override = Some(json!({"ok":true,"enabled":true,"encoders":[]}));
    tick(&mut pipeline, &mut runtime, &mut plane, 2);
    assert_eq!(json!(pipeline.streams[&1].encoder), software["identity"]);
    assert_eq!(runtime.commands.iter().filter(|command| matches!(command,
        Command::Request {service,payload,..} if service == ENCODE && payload["action"] == "enumerate")).count(), 1);
}

#[test]
fn gpu_processing_is_kept_out_of_encoder_probe_and_open() {
    let (mut pipeline, mut runtime, mut plane) = setup();
    let mut operation = auto_open();
    let Operation::Open { configuration, .. } = &mut operation else {
        unreachable!()
    };
    configuration.color_mode = amaterasu_media::ColorMode::Bt601Limited;
    configuration.gpu_processing = Some(crate::model::GpuProcessing {
        service: "example.processor/1".into(),
        enabled: true,
        source_hdr_required: false,
        settings: serde_json::Map::new(),
        live_settings: None,
    });
    pipeline.handle("alice", 99, operation, &mut |command| runtime.send(command));
    tick(&mut pipeline, &mut runtime, &mut plane, 18);
    let requests: Vec<_> = runtime
        .commands
        .iter()
        .filter_map(|command| match command {
            Command::Request {
                service, payload, ..
            } if service == ENCODE
                && matches!(payload["action"].as_str(), Some("probe" | "open")) =>
            {
                Some(payload)
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        requests.len(),
        2,
        "probe and open must both reach the encoder"
    );
    for request in requests {
        assert!(request["configuration"].get("gpu_processing").is_none());
        assert_eq!(
            request["configuration"]["color_mode"],
            json!("bt601_limited")
        );
    }
    assert!(matches!(pipeline.streams[&1].stage, Stage::Running));
    assert!(pipeline.streams[&1].configuration.gpu_processing.is_some());
}

#[test]
fn full_range_hdr_probe_accepts_real_encoder_reply_and_checks_correlation() {
    let identity = EncoderIdentity {
        clsid: "amaterasu.hardware.nvenc-cuda.hevc".into(),
        hardware_url: Some("pci:0000:01:00.0".into()),
        friendly_name: "NVIDIA GeForce RTX 4090 NVENC HEVC (CUDA)".into(),
    };
    let mut configuration = open_configuration();
    configuration.width = 2560;
    configuration.height = 1440;
    configuration.fps = 120;
    configuration.bitrate = 20_000_000;
    configuration.codec = amaterasu_media::VideoCodec::Hevc;
    configuration.video_stream_format = amaterasu_module_sdk::VideoStreamFormat {
        codec: amaterasu_module_sdk::VideoCodec::Hevc,
        bit_depth: 10,
        chroma_sampling: Default::default(),
        dynamic_range: amaterasu_module_sdk::DynamicRange::Hdr,
    };
    configuration.color_mode = amaterasu_media::ColorMode::Bt709Full;
    configuration.max_reference_frames = 1;
    configuration.sw_preset = Some("superfast".into());
    configuration.sw_tune = Some("zerolatency".into());
    configuration.gpu_processing = Some(crate::model::GpuProcessing {
        service: "amaterasu.rtx-hdr/1".into(),
        enabled: true,
        source_hdr_required: false,
        settings: serde_json::Map::new(),
        live_settings: None,
    });
    // Captured from the built encoder's actual NVENC probe: default fields
    // are omitted by the encoder rather than echoed verbatim.
    let mut reply = json!({"code":null,"codec":"hevc","configuration":{
        "bitrate":20000000,"codec":"hevc","color_mode":"bt709_full","fps":120,
        "height":1440,"max_reference_frames":1,"sw_preset":"superfast",
        "sw_tune":"zerolatency","video_stream_format":{"bit_depth":10,"codec":"hevc","dynamic_range":"hdr"},"width":2560
    },"encoder":identity,"ok":true,"reason":null,"settled":true,"usable":true});
    assert_eq!(
        encoder::probe_result(&identity, &configuration, &reply),
        Ok(None)
    );
    reply["configuration"]["fps"] = json!(60);
    assert_eq!(
        encoder::probe_result(&identity, &configuration, &reply),
        Err("invalid_encoder_probe_reply")
    );
}

#[test]
fn explicit_encoder_selection_never_probes_or_substitutes_another_candidate() {
    for selection in [
        EncoderSelection::Identity(encoder_identity()),
        EncoderSelection::Index(0),
    ] {
        let (mut pipeline, mut runtime, mut plane) = setup();
        runtime.encoder_open_error = Some("encoder_open_failed");
        let mut operation = open();
        let Operation::Open { encoder, .. } = &mut operation else {
            unreachable!()
        };
        *encoder = selection;
        pipeline.handle("alice", 99, operation, &mut |command| runtime.send(command));
        tick(&mut pipeline, &mut runtime, &mut plane, 20);
        assert!(!runtime.commands.iter().any(|command| matches!(command,
            Command::Request {service,payload,..} if service == ENCODE && payload["action"] == "probe")));
        assert!(pipeline.streams.is_empty());
        let attempts: Vec<_> = runtime
            .commands
            .iter()
            .filter_map(|command| match command {
                Command::Request {
                    service, payload, ..
                } if service == ENCODE && payload["action"] == "open" => Some(&payload["encoder"]),
                _ => None,
            })
            .collect();
        assert_eq!(attempts, [&json!(encoder_identity())]);
    }
}

#[test]
fn explicit_advanced_formats_are_probed_before_any_capture_effect() {
    for dynamic_range in [
        amaterasu_module_sdk::DynamicRange::Sdr,
        amaterasu_module_sdk::DynamicRange::Hdr,
    ] {
        for usable in [false, true] {
            let (mut pipeline, mut runtime, mut plane) = setup();
            let mut operation = open();
            let Operation::Open { configuration, .. } = &mut operation else {
                unreachable!()
            };
            configuration.video_stream_format = amaterasu_module_sdk::VideoStreamFormat {
                codec: amaterasu_module_sdk::VideoCodec::Hevc,
                bit_depth: 10,
                chroma_sampling: Default::default(),
                dynamic_range,
            };
            configuration.normalize_codec().unwrap();
            let frozen = configuration.clone();
            runtime.encoder_probe_replies.insert(
                encoder_identity().clsid.clone(),
                probe_reply(&json!(encoder_identity()), &json!(configuration), usable),
            );
            pipeline.source_preflight_routes.insert(
                "desktop".into(),
                crate::model::SourcePreflightRoute {
                    provider: CaptureProvider::Dxgi,
                    source_class: amaterasu_module_sdk::capture::SourceClass::DesktopOutput,
                },
            );
            plane.source_format_open = true;
            let operation: Operation = serde_json::from_value(json!({
                "action":"open", "output":"display-1", "capture_provider":"dxgi",
                "encoder":encoder_identity(), "configuration":frozen,
                "source_capture_context":{"route_key":"desktop"},
            }))
            .unwrap();
            pipeline.handle("alice", 99, operation, &mut |command| runtime.send(command));
            tick(&mut pipeline, &mut runtime, &mut plane, 20);
            let probe = runtime.commands.iter().position(|command| matches!(command,
                Command::Request {service,payload,..} if service == ENCODE && payload["action"] == "probe" && payload["configuration"] == json!(frozen))).expect("exact selected configuration was probed");
            let capture = runtime.commands.iter().position(|command| matches!(command,
                Command::Request {service,payload,..} if service == CAPTURE && payload["action"] == "open"));
            if usable {
                let capture = capture.expect("supported provider may open capture");
                assert!(probe < capture);
                let Command::Request { payload, .. } = &runtime.commands[capture] else {
                    unreachable!()
                };
                assert_eq!(
                    payload["source_format"],
                    json!({"bit_depth":10,"dynamic_range":dynamic_range})
                );
                assert_eq!(plane.source_queries.len(), 1);
            } else {
                assert!(capture.is_none(), "unsupported encoder cannot open capture");
                assert_eq!(runtime.open_effects, 0);
                assert!(pipeline.streams.is_empty());
            }
            assert_eq!(runtime.commands.iter().filter(|command| matches!(command,
                Command::Request {service,payload,..} if service == ENCODE && payload["action"] == "probe")).count(), 1, "explicit selection never probes an alternative");
        }
    }
}

#[test]
fn auto_rejects_uncorrelated_or_unsettled_probe_results_before_capture() {
    for mutation in [
        "configuration",
        "identity",
        "codec",
        "settled",
        "code",
        "transport_error",
    ] {
        let (mut pipeline, mut runtime, mut plane) = setup();
        let operation = auto_open();
        let Operation::Open { configuration, .. } = &operation else {
            unreachable!()
        };
        let mut reply = probe_reply(&json!(encoder_identity()), &json!(configuration), false);
        match mutation {
            "configuration" => reply["configuration"]["sw_tune"] = json!(""),
            "identity" => reply["encoder"]["hardware_url"] = json!("other-device"),
            "codec" => reply["codec"] = json!("av1"),
            "settled" => reply["settled"] = json!(false),
            "code" => reply["code"] = json!("permission_denied"),
            "transport_error" => reply = error("encoder_probe_cleanup_failed"),
            _ => unreachable!(),
        }
        runtime
            .encoder_probe_replies
            .insert(encoder_identity().clsid, reply);
        pipeline.handle("alice", 99, operation, &mut |command| runtime.send(command));
        tick(&mut pipeline, &mut runtime, &mut plane, 8);
        assert_eq!(runtime.open_effects, 0, "{mutation}");
        assert!(pipeline.streams.is_empty(), "{mutation}");
        assert_eq!(
            runtime.completed.last().unwrap().1["code"],
            "invalid_encoder_probe_reply"
        );
    }
}

#[test]
fn auto_probe_deadline_cancellation_uncertainty_and_result_release_gate_capture() {
    for boundary in ["deadline", "cancel", "uncertain", "release"] {
        let (mut pipeline, mut runtime, mut plane) = setup();
        runtime.hold_encoder_probes = true;
        pipeline.handle("alice", 99, auto_open(), &mut |command| {
            runtime.send(command)
        });
        tick(&mut pipeline, &mut runtime, &mut plane, 2);
        assert!(pipeline.streams[&1].stage == Stage::ProbeEncoder);
        if boundary == "uncertain" {
            runtime.lose_probe_accept = true;
        }
        tick(&mut pipeline, &mut runtime, &mut plane, 1);
        assert_eq!(runtime.open_effects, 0);
        match boundary {
            "deadline" => {
                pipeline.streams.get_mut(&1).unwrap().opened_at =
                    Instant::now() - Duration::from_secs(6)
            }
            "cancel" => runtime.cancelled = true,
            "release" => {
                runtime.hold_encoder_probes = false;
                runtime.release_failures = 10;
            }
            "uncertain" => {}
            _ => unreachable!(),
        }
        tick(&mut pipeline, &mut runtime, &mut plane, 6);
        assert_eq!(runtime.open_effects, 0, "{boundary}");
        assert_eq!(runtime.commands.iter().filter(|command| matches!(command,
            Command::Request {service,payload,..} if service == ENCODE && payload["action"] == "probe")).count(),
            if boundary == "uncertain" { 2 } else { 1 }, "{boundary}");
        if boundary == "release" {
            assert!(pipeline.streams[&1].unsettled.is_some());
        } else {
            assert!(pipeline.streams.is_empty(), "{boundary}");
        }
    }
}

#[test]
fn pending_selection_deadline_and_parent_cancellation_release_without_allocation() {
    for cancel_parent in [false, true] {
        let (mut pipeline, mut runtime, mut plane) = setup();
        runtime.hold_encoder_enumeration = true;
        let mut operation = open();
        let Operation::Open { encoder, .. } = &mut operation else {
            unreachable!()
        };
        *encoder = EncoderSelection::Index(0);
        pipeline.handle("alice", 99, operation, &mut |command| runtime.send(command));
        tick(&mut pipeline, &mut runtime, &mut plane, 1);
        if cancel_parent {
            runtime.cancelled = true;
        } else {
            pipeline.streams.values_mut().next().unwrap().opened_at =
                Instant::now() - Duration::from_secs(6);
        }
        tick(&mut pipeline, &mut runtime, &mut plane, 4);
        assert!(pipeline.streams.is_empty());
        assert_eq!(runtime.open_effects, 0);
        assert!(
            runtime
                .commands
                .iter()
                .any(|command| matches!(command, Command::Cancel { request: 1 }))
        );
        assert!(
            runtime
                .commands
                .iter()
                .any(|command| matches!(command, Command::ReleaseResult { request: 1 }))
        );
    }
}

#[test]
fn selection_release_failure_blocks_allocation_until_settled() {
    let (mut pipeline, mut runtime, mut plane) = setup();
    let mut operation = open();
    let Operation::Open { encoder, .. } = &mut operation else {
        unreachable!()
    };
    *encoder = EncoderSelection::Index(0);
    pipeline.handle("alice", 99, operation, &mut |command| runtime.send(command));
    tick(&mut pipeline, &mut runtime, &mut plane, 2);
    runtime.release_failures = 1;
    tick(&mut pipeline, &mut runtime, &mut plane, 1);
    assert_eq!(runtime.open_effects, 0);
    tick(&mut pipeline, &mut runtime, &mut plane, 4);
    assert_eq!(runtime.open_effects, 2);
    assert!(pipeline.streams.values().next().unwrap().stage == Stage::Running);
}

#[test]
fn explicit_software_ignores_hardware_and_preserves_unavailable_reason() {
    for available in [false, true] {
        let (mut pipeline, mut runtime, mut plane) = setup();
        let mut encoders = vec![candidate_description("hardware", true)];
        if available {
            encoders.push(candidate_description(SOFTWARE_ENCODER_ID, false));
        }
        runtime.encoder_enumeration_override = Some(
            json!({"ok":true,"enabled":true,"encoders":encoders,"software_encoder":{"reason":"x264_headers_unavailable"}}),
        );
        let mut operation = open();
        let Operation::Open { encoder, .. } = &mut operation else {
            unreachable!()
        };
        *encoder = EncoderSelection::Backend(EncoderBackend::Software);
        pipeline.handle("alice", 99, operation, &mut |command| runtime.send(command));
        tick(&mut pipeline, &mut runtime, &mut plane, 16);
        if available {
            assert_eq!(
                pipeline.streams[&1].encoder.as_ref().unwrap().clsid,
                SOFTWARE_ENCODER_ID
            );
            assert!(pipeline.streams[&1].fallback_encoder.is_none());
        } else {
            assert!(pipeline.streams.is_empty());
            assert_eq!(runtime.open_effects, 0);
            assert_eq!(
                runtime.completed.last().unwrap().1["code"],
                "x264_headers_unavailable"
            );
        }
    }
}

#[test]
fn invalid_nvenc_policies_fail_before_capture_or_encoder_allocation() {
    for settings in [json!({"nvenc_preset":0}), json!({"nvenc_vbv_increase":401})] {
        let (mut pipeline, mut runtime, mut plane) = setup();
        let mut operation = open();
        let Operation::Open { configuration, .. } = &mut operation else {
            unreachable!()
        };
        configuration.nvenc_settings = serde_json::from_value(settings).unwrap();
        pipeline.handle("alice", 99, operation, &mut |command| runtime.send(command));
        tick(&mut pipeline, &mut runtime, &mut plane, 4);
        assert!(pipeline.streams.is_empty());
        assert_eq!(runtime.open_effects, 0);
        assert!(
            !runtime
                .commands
                .iter()
                .any(|command| matches!(command, Command::Request { .. }))
        );
        assert_eq!(
            runtime.completed.last().unwrap().1["code"],
            "invalid_nvenc_settings"
        );
    }
}

#[test]
fn selected_replacement_provider_receives_tuning_in_probe_and_running_open() {
    let (mut nvenc, mut amd) = (open_configuration(), open_configuration());
    nvenc.nvenc_settings.nvenc_preset = 7;
    nvenc.nvenc_settings.nvenc_twopass = amaterasu_module_sdk::NvencTwoPass::FullRes;
    amd.codec = VideoCodec::Av1;
    amd.amd_av1_latency_mode = AmdAv1LatencyMode::Realtime;

    for (configuration, field) in [(nvenc, "nvenc_settings"), (amd, "amd_av1_latency_mode")] {
        let (mut pipeline, mut runtime, mut plane) = setup();
        pipeline
            .encoder_providers
            .insert("vendor".into(), "example.encode/1".into());
        let codec = codec_name(configuration.codec);
        runtime.encoder_enumeration_override = Some(json!({
            "ok":true,"enabled":true,"encoders":[{
                "identity":{"clsid":"vendor.encoder","friendly_name":"Vendor","hardware_url":null},
                "name":"Vendor","codec":codec,"hardware":true
            }]
        }));
        let expected = json!(&configuration)[field].clone();
        let mut operation = auto_open();
        let Operation::Open {
            configuration: selected,
            encoder_provider,
            ..
        } = &mut operation
        else {
            unreachable!()
        };
        **selected = configuration;
        *encoder_provider = Some("vendor".into());

        pipeline.handle("alice", 99, operation, &mut |command| runtime.send(command));
        tick(&mut pipeline, &mut runtime, &mut plane, 20);
        assert_eq!(
            runtime.completed[0].1["state"], "running",
            "{:?}",
            runtime.completed
        );
        for action in ["probe", "open"] {
            let request = runtime
                .commands
                .iter()
                .find_map(|command| match command {
                    Command::Request {
                        service, payload, ..
                    } if service == "example.encode/1" && payload["action"] == action => {
                        Some(payload)
                    }
                    _ => None,
                })
                .unwrap_or_else(|| panic!("replacement did not receive {action}"));
            assert_eq!(request["configuration"][field], expected);
        }
    }
}

#[test]
fn selected_provider_policy_rejection_retains_the_reason() {
    let (mut nvenc, mut amd) = (open_configuration(), open_configuration());
    nvenc.nvenc_settings.nvenc_preset = 7;
    amd.amd_av1_latency_mode = AmdAv1LatencyMode::Realtime;

    for (configuration, code) in [
        (nvenc, "nvenc_settings_unsupported"),
        (amd, "amd_av1_latency_mode_unsupported"),
    ] {
        let (mut pipeline, mut runtime, mut plane) = setup();
        runtime
            .encoder_probe_replies
            .insert(encoder_identity().clsid, error(code));
        let mut operation = auto_open();
        let Operation::Open {
            configuration: selected,
            ..
        } = &mut operation
        else {
            unreachable!()
        };
        **selected = configuration;

        pipeline.handle("alice", 99, operation, &mut |command| runtime.send(command));
        tick(&mut pipeline, &mut runtime, &mut plane, 20);
        assert_eq!(runtime.completed[0].1["code"], code);
        assert_eq!(runtime.open_effects, 0);
    }
}

#[test]
fn registered_external_capture_routes_control_and_cpu_frames_by_identity() {
    let settings: Settings = serde_json::from_value(json!({
        "enabled": true, "capture_providers": [],
        "external_capture_providers": {"acme":"acme.capture/1", "other":"other.capture/1"}
    }))
    .unwrap();
    assert!(settings.validate().is_ok());
    let mut pipeline = Pipeline::new(
        settings,
        "test".into(),
        Arc::new(Mutex::new(Queues::default())),
    );
    let mut runtime = Runtime::default();
    let mut plane = FakePlane::default();
    let external_open = |name: &str| {
        let mut request = open();
        if let Operation::Open {
            capture_provider, ..
        } = &mut request
        {
            *capture_provider = serde_json::from_value(json!(name)).unwrap();
        }
        request
    };
    pipeline.handle("alice", 1, external_open("acme"), &mut |command| {
        runtime.send(command)
    });
    tick(&mut pipeline, &mut runtime, &mut plane, 12);
    assert_eq!(pipeline.streams[&1].provider.service(), "acme.capture/1");
    assert!(runtime.commands.iter().any(|command| matches!(command, Command::Request { service, payload, .. } if service == "acme.capture/1" && payload["action"] == "open")));
    assert!(
        plane
            .inputs
            .iter()
            .any(|input| input.0.service() == "acme.capture/1")
    );
    assert!(
        plane
            .frame_paths
            .iter()
            .all(|path| *path == crate::plane::FramePath::Cpu)
    );
    pipeline.handle("bob", 2, external_open("other"), &mut |command| {
        runtime.send(command)
    });
    tick(&mut pipeline, &mut runtime, &mut plane, 12);
    assert_eq!(pipeline.streams[&2].provider.service(), "other.capture/1");
    assert!(runtime.commands.iter().any(|command| matches!(command, Command::Request { service, payload, .. } if service == "other.capture/1" && payload["action"] == "open")));
    assert!(
        plane
            .inputs
            .iter()
            .any(|input| input.0.service() == "other.capture/1")
    );
    pipeline.handle("alice", 3, Operation::Close { stream: 2 }, &mut |command| {
        runtime.send(command)
    });
    assert_eq!(runtime.completed.last().unwrap().1["code"], "not_found");
    pipeline.handle("alice", 4, external_open("unregistered"), &mut |command| {
        runtime.send(command)
    });
    assert_eq!(
        runtime.completed.last().unwrap().1["code"],
        "capture_provider_not_allowed"
    );
    pipeline.handle("alice", 5, Operation::Close { stream: 1 }, &mut |command| {
        runtime.send(command)
    });
    tick(&mut pipeline, &mut runtime, &mut plane, 16);
    assert!(runtime.commands.iter().any(|command| matches!(command, Command::Request { service, payload, .. } if service == "acme.capture/1" && payload["action"] == "close")));
    assert!(pipeline.streams.contains_key(&2));
}

#[test]
fn external_encoder_keeps_control_and_native_affinity_through_cleanup() {
    let (mut pipeline, mut runtime, mut plane) = setup();
    pipeline
        .encoder_providers
        .insert("vendor".into(), "example.encode/1".into());
    let mut operation = auto_open();
    if let Operation::Open {
        encoder_provider,
        operation_id,
        ..
    } = &mut operation
    {
        *encoder_provider = Some("vendor".into());
        *operation_id = Some("external-test".into());
    }
    pipeline.handle("alice", 99, operation, &mut |command| runtime.send(command));
    tick(&mut pipeline, &mut runtime, &mut plane, 20);
    assert_eq!(
        pipeline.streams[&1].response(1)["encoder_provider"],
        "vendor"
    );
    assert!(
        plane
            .selected_encoders
            .iter()
            .all(|service| service == "example.encode/1")
    );
    for action in ["enumerate", "probe", "open"] {
        assert!(runtime.commands.iter().any(|command| matches!(command, Command::Request { service, payload, .. } if service == "example.encode/1" && payload["action"] == action)), "missing {action}");
    }
    pipeline.handle("bob", 100, Operation::Close { stream: 1 }, &mut |command| {
        runtime.send(command)
    });
    assert!(pipeline.streams.contains_key(&1));
    pipeline.handle(
        "alice",
        101,
        Operation::Close { stream: 1 },
        &mut |command| runtime.send(command),
    );
    tick(&mut pipeline, &mut runtime, &mut plane, 20);
    assert!(runtime.commands.iter().any(|command| matches!(command, Command::Request {service, payload, ..} if service == "example.encode/1" && payload["action"] == "close" && payload["session_id"] == 51)));
    assert!(
        !runtime
            .commands
            .iter()
            .any(|command| matches!(command, Command::Request {service, ..} if service == ENCODE))
    );
}

#[test]
fn external_encoder_rejects_unknown_and_raw_service_selection() {
    let (mut pipeline, mut runtime, _) = setup();
    for provider in ["missing", "example.encode/1"] {
        let mut operation = open();
        if let Operation::Open {
            encoder_provider, ..
        } = &mut operation
        {
            *encoder_provider = Some(provider.into());
        }
        pipeline.handle("alice", 99, operation, &mut |command| runtime.send(command));
        assert_eq!(
            runtime.completed.last().unwrap().1["code"],
            "encoder_provider_not_allowed"
        );
    }
    assert!(pipeline.streams.is_empty());
}

#[test]
fn source_open_owns_operation_without_opening_capture_and_routes_cleanup() {
    let (mut pipeline, mut runtime, mut plane) = setup();
    pipeline.source_encoders.insert(
        "fixture".into(),
        crate::model::SourceEncoderRegistration {
            extension_profiles: Vec::new(),
            submitted: false,
            control_service: "example.encode/1".into(),
            native_service: "example.encode-provider/1".into(),
            source_ids: [42].into(),
        },
    );
    let source = |source_id| Operation::OpenSource {
        packet_boundaries: true,
        operation_id: Some("source-op".into()),
        source_id,
        encoder_options: None,
        encoder_provider: "fixture".into(),
        encoder: EncoderSelection::Identity(encoder_identity()),
        configuration: Box::new(open_configuration()),
    };
    pipeline.handle("alice", 99, source(42), &mut |command| {
        runtime.send(command)
    });
    tick(&mut pipeline, &mut runtime, &mut plane, 5);
    assert_eq!(pipeline.streams[&1].stage, Stage::Running);
    assert_eq!(plane.source_starts, vec![(1, 51, 42)]);
    assert!(plane.geometry_checks.is_empty());
    assert!(runtime.commands.iter().any(|command| matches!(command, Command::Request {service, payload, ..} if service == "example.encode/1" && payload["action"] == "open" && payload["source_id"] == 42 && payload["mode"] == "source")));
    assert!(!runtime.commands.iter().any(|command| matches!(command, Command::Request { service, payload, .. } if capture_provider_for_service(service).is_some() && payload["action"] == "open")));
    pipeline.handle("alice", 100, source(42), &mut |command| {
        runtime.send(command)
    });
    assert_eq!(runtime.completed.last().unwrap().1["stream"], 1);
    pipeline.handle("alice", 101, source(43), &mut |command| {
        runtime.send(command)
    });
    assert_eq!(
        runtime.completed.last().unwrap().1["code"],
        "encoder_source_not_allowed"
    );
    pipeline.handle("bob", 102, Operation::Close { stream: 1 }, &mut |command| {
        runtime.send(command)
    });
    assert_eq!(runtime.completed.last().unwrap().1["code"], "not_found");
    pipeline.handle(
        "alice",
        103,
        Operation::Close { stream: 1 },
        &mut |command| runtime.send(command),
    );
    tick(&mut pipeline, &mut runtime, &mut plane, 10);
    assert!(!pipeline.streams.contains_key(&1));
    assert!(runtime.commands.iter().any(|command| matches!(command, Command::Request {service, payload, ..} if service == "example.encode/1" && payload["action"] == "close" && payload["session_id"] == 51)));
    assert!(!runtime.commands.iter().any(|command| matches!(command, Command::Request {service, payload, ..} if capture_provider_for_service(service).is_some() && matches!(payload["action"].as_str(), Some("lookup" | "close")))));
}

#[test]
fn extension_source_requires_trusted_profile_and_configured_unit_service() {
    use amaterasu_contracts::media_profile::{FormatId, VideoProfile};
    let profile = VideoProfile {
        codec: FormatId {
            namespace_id: 7,
            value: 8,
            schema: 1,
        },
        framing: FormatId {
            namespace_id: 7,
            value: 9,
            schema: 1,
        },
        wire_selector: 4,
        payload_type: 100,
        encoding_name: "EXAMPLE".into(),
        media_format: None,
        wire_attributes: Vec::new(),
    };
    let (mut pipeline, mut runtime, mut plane) = setup();
    pipeline.source_encoders.insert(
        "fixture".into(),
        crate::model::SourceEncoderRegistration {
            control_service: "example.encode/1".into(),
            native_service: "example.encode-native/1".into(),
            source_ids: [42].into(),
            extension_profiles: vec![profile.clone()],
            submitted: false,
        },
    );
    let source = || {
        let mut configuration = open_configuration();
        configuration.extension_profile = Some(profile.clone());
        Operation::OpenSource {
            packet_boundaries: true,
            operation_id: None,
            source_id: 42,
            encoder_options: None,
            encoder_provider: "fixture".into(),
            encoder: EncoderSelection::Identity(encoder_identity()),
            configuration: Box::new(configuration),
        }
    };
    pipeline.handle("alice", 91, source(), &mut |command| runtime.send(command));
    assert_eq!(
        runtime.completed.last().unwrap().1["code"],
        "encoder_extension_profile_not_allowed"
    );
    pipeline.unit_service_enabled = true;
    pipeline.handle("alice", 92, source(), &mut |command| runtime.send(command));
    tick(&mut pipeline, &mut runtime, &mut plane, 5);
    assert_eq!(plane.source_starts, [(1, 51, 42)]);
    let response = &runtime
        .completed
        .iter()
        .find(|(id, _)| *id == 92)
        .unwrap_or_else(|| {
            panic!(
                "completed {:?}; parent {:?}; stage {:?}",
                runtime.completed,
                pipeline.streams[&1].parent,
                stage_name(pipeline.streams[&1].stage)
            )
        })
        .1;
    assert_eq!(response["negotiated_unit"]["stream"], 1);
    assert_eq!(response["negotiated_unit"]["offer_id"], 4);
    assert_eq!(response["negotiated_unit"]["source_id"], 42);
}

#[test]
fn unavailable_extension_fences_its_explicit_requests_and_standard_video_runs() {
    let profile = json!({
        "codec":{"namespace_id":7,"value":8,"schema":1},
        "framing":{"namespace_id":7,"value":9,"schema":1},
        "wire_selector":4,"payload_type":100,"encoding_name":"EXAMPLE"
    });
    let settings: Settings = serde_json::from_value(json!({
        "enabled":true, "capture_providers":["dxgi"], "unit_service":"fixture.units/1",
        "source_encoder_providers": {"fixture": {
            "control_service":"fixture.optional-control/1", "native_service":"fixture.optional-encoder/1",
            "source_ids":[1], "extension_profiles":[profile], "submitted":true
        }},
        "external_encoder_consumers":{"fixture":"fixture.optional-consumer/1"}
    })).unwrap();
    settings.validate().unwrap();
    let mut pipeline = Pipeline::new(
        settings,
        "test".into(),
        Arc::new(Mutex::new(Queues::default())),
    );
    pipeline.set_unavailable_extensions(["fixture.optional-control/1".into()].into());
    let mut runtime = Runtime::default();
    let mut plane = FakePlane::default();

    let mut configuration = open_configuration();
    configuration.extension_profile = Some(serde_json::from_value(profile).unwrap());
    for (id, action) in [(91, "probe_source"), (92, "open")] {
        let mut payload = json!({
            "action":action, "source_id":1, "encoder_provider":"fixture",
            "encoder":encoder_identity(), "configuration":configuration
        });
        if action == "open" {
            payload["capture_provider"] = json!("dxgi");
            payload["output"] = json!("display-1");
        }
        let operation = serde_json::from_value(payload).unwrap();
        pipeline.handle("alice", id, operation, &mut |command| runtime.send(command));
        assert_eq!(
            runtime.completed.last().unwrap().1["code"],
            "encoder_source_unavailable"
        );
    }
    assert!(
        !runtime
            .commands
            .iter()
            .any(|command| matches!(command, Command::Request { .. }))
    );
    pipeline.handle("alice", 93, auto_open(), &mut |command| {
        runtime.send(command)
    });
    tick(&mut pipeline, &mut runtime, &mut plane, 20);
    assert_eq!(runtime.completed.last().unwrap().1["state"], "running");
    assert_eq!(pipeline.streams[&1].encoder_service, ENCODE);
}

#[test]
fn explicitly_registered_generic_consumer_routes_capture_to_generic_plane() {
    let (mut pipeline, mut runtime, mut plane) = setup();
    pipeline
        .encoder_providers
        .insert("vendor".into(), "example.encode/1".into());
    pipeline.encoder_consumers.insert("vendor".into());
    let mut operation = open();
    if let Operation::Open {
        encoder_provider, ..
    } = &mut operation
    {
        *encoder_provider = Some("vendor".into());
    }
    pipeline.handle("alice", 99, operation, &mut |command| runtime.send(command));
    tick(&mut pipeline, &mut runtime, &mut plane, 8);
    assert_eq!(pipeline.streams[&1].frame_path, FramePath::Generic);
    assert!(plane.frame_paths.contains(&FramePath::Generic));
}

#[test]
fn generic_drain_keeps_capture_and_consumer_until_output_finishes() {
    let (mut pipeline, mut runtime, mut plane) = setup();
    pipeline
        .encoder_providers
        .insert("vendor".into(), "example.encode/1".into());
    pipeline.encoder_consumers.insert("vendor".into());
    let mut operation = open();
    if let Operation::Open {
        encoder_provider, ..
    } = &mut operation
    {
        *encoder_provider = Some("vendor".into());
    }
    pipeline.handle("alice", 99, operation, &mut |command| runtime.send(command));
    tick(&mut pipeline, &mut runtime, &mut plane, 6);
    plane.retired_events.clear();
    runtime.commands.clear();
    pipeline.handle(
        "alice",
        100,
        Operation::Drain { stream: 1 },
        &mut |command| runtime.send(command),
    );
    tick(&mut pipeline, &mut runtime, &mut plane, 4);
    assert_eq!(pipeline.streams[&1].stage, Stage::Draining);
    assert_eq!(plane.drains, 1);
    assert!(plane.retired_events.is_empty());
    assert!(!runtime.commands.iter().any(
        |command| matches!(command, Command::Request {payload, ..} if payload["action"] == "close")
    ));
}

#[test]
fn generic_missing_callback_ack_fails_before_frame_forwarding() {
    for missing_capture in [true, false] {
        let (mut pipeline, mut runtime, mut plane) = setup();
        pipeline
            .encoder_providers
            .insert("vendor".into(), "example.encode/1".into());
        pipeline.encoder_consumers.insert("vendor".into());
        runtime.omit_capture_contract = missing_capture;
        runtime.omit_encoder_contract = !missing_capture;
        let mut operation = open();
        if let Operation::Open {
            encoder_provider, ..
        } = &mut operation
        {
            *encoder_provider = Some("vendor".into());
        }
        pipeline.handle("alice", 99, operation, &mut |command| runtime.send(command));
        tick(&mut pipeline, &mut runtime, &mut plane, 12);
        assert!(plane.frame_paths.is_empty());
        let expected = if missing_capture {
            "resource_capture_clock_unconfirmed"
        } else {
            "resource_clock_unconfirmed"
        };
        assert!(
            pipeline
                .recent
                .iter()
                .any(|(_, status)| status["error"] == expected)
        );
    }
}

#[test]
fn source_options_are_forwarded_and_part_of_operation_identity() {
    let (mut pipeline, mut runtime, mut plane) = setup();
    pipeline.source_encoders.insert(
        "fixture".into(),
        crate::model::SourceEncoderRegistration {
            extension_profiles: Vec::new(),
            submitted: false,
            control_service: "example.encode/1".into(),
            native_service: "example.encode-provider/1".into(),
            source_ids: [42].into(),
        },
    );
    let source = |options| Operation::OpenSource {
        packet_boundaries: false,
        operation_id: Some("source-options".into()),
        source_id: 42,
        encoder_options: Some(options),
        encoder_provider: "fixture".into(),
        encoder: EncoderSelection::Identity(encoder_identity()),
        configuration: Box::new(open_configuration()),
    };
    pipeline.handle("alice", 99, source(json!({"quality":7})), &mut |command| {
        runtime.send(command)
    });
    tick(&mut pipeline, &mut runtime, &mut plane, 5);
    assert!(runtime.commands.iter().any(|command| matches!(command, Command::Request {payload, ..} if payload["action"] == "open" && payload["encoder_options"] == json!({"quality":7}))));
    pipeline.handle("alice", 100, source(json!({"quality":8})), &mut |command| {
        runtime.send(command)
    });
    assert_eq!(
        runtime.completed.last().unwrap().1["code"],
        "operation_conflict"
    );
}

#[test]
fn external_options_require_explicit_alias_and_preserve_replay_identity() {
    let (mut pipeline, mut runtime, mut plane) = setup();
    pipeline
        .encoder_providers
        .insert("vendor".into(), "example.encode/1".into());
    let specification = |alias: Option<&str>, quality| OpenSpec {
        capture_binding: None,
        source_capture_context: None,
        packet_boundaries: false,
        operation_id: Some("external-options".into()),
        provider: CaptureProvider::Dxgi,
        auto_capture: false,
        constant_rate: false,
        wgc_pacing_smoothing: true,
        minimum_fps_target: 20.0,
        output: "display-1".into(),
        encoder: EncoderSelection::Identity(encoder_identity()),
        encoder_provider: alias.map(str::to_owned),
        source_id: None,
        encoder_options: Some(json!({"quality":quality})),
        configuration: open_configuration(),
    };
    pipeline.handle(
        "alice",
        98,
        Operation::OpenWithOptions {
            specification: Box::new(specification(None, 1)),
        },
        &mut |command| runtime.send(command),
    );
    assert_eq!(
        runtime.completed.last().unwrap().1["code"],
        "encoder_options_require_external_provider"
    );
    pipeline.handle(
        "alice",
        99,
        Operation::OpenWithOptions {
            specification: Box::new(specification(Some("vendor"), 1)),
        },
        &mut |command| runtime.send(command),
    );
    tick(&mut pipeline, &mut runtime, &mut plane, 5);
    assert!(runtime.commands.iter().any(|command| matches!(command, Command::Request { service, payload, .. } if service == "example.encode/1" && payload["action"] == "open" && payload["encoder_options"] == json!({"quality":1}))));
    pipeline.handle(
        "alice",
        100,
        Operation::OpenWithOptions {
            specification: Box::new(specification(Some("vendor"), 2)),
        },
        &mut |command| runtime.send(command),
    );
    assert_eq!(
        runtime.completed.last().unwrap().1["code"],
        "operation_conflict"
    );
}
#[test]
fn capture_observations_require_a_complete_supported_native_identity() {
    let mut payload = json!({"observed_capture": {
        "version": 1, "protocol": "wayland-wl-output", "compositor_id":"ab".repeat(32), "registry_global": 17,
        "output_name": "Virtual-9", "width": 1920, "height": 1080,
        "refresh_millihz": 60000
    }});
    let observed = super::observed_capture(&payload).unwrap().unwrap();
    assert_eq!(observed.registry_global, 17);
    assert_eq!(observed.output_name, "Virtual-9");
    payload["observed_capture"]["registry_global"] = json!(0);
    assert!(super::observed_capture(&payload).is_err());
    payload["observed_capture"]["registry_global"] = json!(17);
    payload["observed_capture"]["refresh_millihz"] = json!(0);
    assert!(super::observed_capture(&payload).is_err());
    assert!(super::observed_capture(&json!({})).unwrap().is_none());
}

#[test]
fn fresh_capture_observation_rechecks_ownership_and_live_lease() {
    let (mut pipeline, mut runtime, mut plane) = setup();
    pipeline.handle("alice", 99, open(), &mut |command| runtime.send(command));
    tick(&mut pipeline, &mut runtime, &mut plane, 4);
    let stream = pipeline.streams.get_mut(&1).unwrap();
    stream.provider = CaptureProvider::Pipewire;
    stream.capture_output = "kwin:Virtual-12".into();
    let capture = stream.capture.unwrap();
    let operation = stream.capture_operation.clone();
    let mut replies = Vec::new();
    let mut source = json!({"ok":true,"stream":capture,"output":"kwin:Virtual-12","operation_id":operation,
        "observed_capture":{"version":1,"protocol":"wayland-wl-output","compositor_id":"ab".repeat(32),"registry_global":73,
        "output_name":"Virtual-12","width":1920,"height":1080,"refresh_millihz":60000}});
    let mut send = |command: Command| -> amaterasu_module_sdk::ModuleResult<Response> {
        Ok(match command {
            Command::Request {
                service,
                payload,
                parent,
                ..
            } => {
                assert_eq!(service, "amaterasu.capture-pipewire/1");
                assert_eq!(payload["action"], "lookup");
                assert_eq!(parent, Some(201));
                Response::Accepted { id: 900 }
            }
            Command::CheckRequest { .. } => Response::Ok,
            Command::TakeResult { .. } => Response::Result {
                payload: source.clone(),
            },
            Command::Complete { request, payload } => {
                replies.push((request, payload));
                Response::Ok
            }
            _ => Response::Ok,
        })
    };
    pipeline.handle(
        "alice",
        201,
        Operation::ObserveCapture { stream: 1 },
        &mut send,
    );
    pipeline.observations.tick(&pipeline.streams, &mut send);
    drop(send);
    assert_eq!(replies[0].1["observed_capture"]["width"], 1920);
    source["observed_capture"]["width"] = json!(2560);
    let mut send = |command: Command| -> amaterasu_module_sdk::ModuleResult<Response> {
        Ok(match command {
            Command::Request { .. } => Response::Accepted { id: 901 },
            Command::CheckRequest { .. } => Response::Ok,
            Command::TakeResult { .. } => Response::Result {
                payload: source.clone(),
            },
            Command::Complete { request, payload } => {
                replies.push((request, payload));
                Response::Ok
            }
            _ => Response::Ok,
        })
    };
    pipeline.handle(
        "alice",
        202,
        Operation::ObserveCapture { stream: 1 },
        &mut send,
    );
    pipeline.observations.tick(&pipeline.streams, &mut send);
    pipeline.handle(
        "alice",
        203,
        Operation::ObserveCapture { stream: 1 },
        &mut send,
    );
    pipeline.streams.get_mut(&1).unwrap().capture = Some(capture + 1);
    pipeline.observations.tick(&pipeline.streams, &mut send);
    pipeline.handle(
        "mallory",
        204,
        Operation::ObserveCapture { stream: 1 },
        &mut send,
    );
    drop(send);
    assert_eq!(replies[1].1["observed_capture"]["width"], 2560);
    assert_eq!(replies[2].1["code"], "capture_observation_unavailable");
    assert_eq!(replies[3].1["code"], "not_found");
}

#[test]
fn capture_observation_fails_closed_for_cancel_and_missing_native_evidence() {
    let (mut pipeline, mut runtime, mut plane) = setup();
    pipeline.handle("alice", 99, open(), &mut |command| runtime.send(command));
    tick(&mut pipeline, &mut runtime, &mut plane, 4);
    let mut completions = Vec::new();
    let mut commands = Vec::new();
    {
        let mut send = |command: Command| -> amaterasu_module_sdk::ModuleResult<Response> {
            commands.push(command.clone());
            Ok(match command {
                Command::Request { .. } => Response::Accepted { id: 901 },
                Command::CheckRequest { .. } => Response::error("request_ended", ""),
                Command::Complete { request, payload } => {
                    completions.push((request, payload));
                    Response::Ok
                }
                _ => Response::Ok,
            })
        };
        pipeline.handle(
            "alice",
            201,
            Operation::ObserveCapture { stream: 1 },
            &mut send,
        );
        let stream = pipeline.streams.get_mut(&1).unwrap();
        stream.provider = CaptureProvider::Pipewire;
        stream.capture_output = "kwin:Virtual-12".into();
        pipeline.handle(
            "alice",
            202,
            Operation::ObserveCapture { stream: 1 },
            &mut send,
        );
        pipeline.observations.tick(&pipeline.streams, &mut send);
    }
    assert_eq!(completions[0].1["code"], "capture_observation_unavailable");
    assert!(
        commands
            .iter()
            .any(|command| matches!(command, Command::Cancel { request: 901 }))
    );
    assert!(!completions.iter().any(|(request, _)| *request == 202));
    let stream = &pipeline.streams[&1];
    let payload = json!({"ok":true,"stream":stream.capture,"output":stream.capture_output,"operation_id":stream.capture_operation});
    let mut result = Value::Null;
    {
        let mut send = |command: Command| -> amaterasu_module_sdk::ModuleResult<Response> {
            Ok(match command {
                Command::Request { .. } => Response::Accepted { id: 902 },
                Command::CheckRequest { .. } => Response::Ok,
                Command::TakeResult { .. } => Response::Result {
                    payload: payload.clone(),
                },
                Command::Complete { payload, .. } => {
                    result = payload;
                    Response::Ok
                }
                _ => Response::Ok,
            })
        };
        pipeline.handle(
            "alice",
            203,
            Operation::ObserveCapture { stream: 1 },
            &mut send,
        );
        pipeline.observations.tick(&pipeline.streams, &mut send);
    }
    assert_eq!(result["code"], "capture_observation_unavailable");
}

#[test]
fn observation_recovers_lost_admission_and_retries_result_release() {
    let (mut pipeline, mut runtime, mut plane) = setup();
    pipeline.handle("alice", 99, open(), &mut |command| runtime.send(command));
    tick(&mut pipeline, &mut runtime, &mut plane, 4);
    let stream = pipeline.streams.get_mut(&1).unwrap();
    stream.provider = CaptureProvider::Pipewire;
    stream.capture_output = "kwin:Virtual-12".into();
    let payload = json!({"ok":true,"stream":stream.capture,"output":stream.capture_output,"operation_id":stream.capture_operation,
        "observed_capture":{"version":1,"protocol":"wayland-wl-output","compositor_id":"ab".repeat(32),"registry_global":73,
        "output_name":"Virtual-12","width":1920,"height":1080,"refresh_millihz":60000}});
    let mut admissions = Vec::new();
    let mut release_count = 0;
    let mut completions = Vec::new();
    let mut send = |command: Command| -> amaterasu_module_sdk::ModuleResult<Response> {
        Ok(match command {
            Command::Request { .. } => {
                admissions.push(command);
                if admissions.len() == 1 {
                    return Err("lost admission".into());
                }
                Response::Accepted { id: 800 }
            }
            Command::CheckRequest { .. } => Response::Ok,
            Command::TakeResult { .. } => Response::Result {
                payload: payload.clone(),
            },
            Command::ReleaseResult { .. } => {
                release_count += 1;
                if release_count == 1 {
                    return Err("lost release".into());
                }
                Response::Ok
            }
            Command::Complete { request, payload } => {
                completions.push((request, payload));
                Response::Ok
            }
            _ => Response::Ok,
        })
    };
    pipeline.handle(
        "alice",
        201,
        Operation::ObserveCapture { stream: 1 },
        &mut send,
    );
    pipeline.observations.tick(&pipeline.streams, &mut send);
    pipeline.observations.tick(&pipeline.streams, &mut send);
    drop(send);
    assert_eq!(admissions.len(), 2);
    assert_eq!(
        serde_json::to_value(&admissions[0]).unwrap(),
        serde_json::to_value(&admissions[1]).unwrap()
    );
    assert_eq!(release_count, 2);
    assert_eq!(completions.len(), 1);
    assert_eq!(completions[0].1["ok"], true);
}

#[test]
fn repeated_observations_release_each_broker_result() {
    let (mut pipeline, mut runtime, mut plane) = setup();
    pipeline.handle("alice", 99, open(), &mut |command| runtime.send(command));
    tick(&mut pipeline, &mut runtime, &mut plane, 4);
    let stream = pipeline.streams.get_mut(&1).unwrap();
    stream.provider = CaptureProvider::Pipewire;
    stream.capture_output = "kwin:Virtual-12".into();
    let payload = json!({"ok":true,"stream":stream.capture,"output":stream.capture_output,"operation_id":stream.capture_operation,
        "observed_capture":{"version":1,"protocol":"wayland-wl-output","compositor_id":"ab".repeat(32),"registry_global":73,
        "output_name":"Virtual-12","width":1920,"height":1080,"refresh_millihz":60000}});
    let mut releases = 0;
    let mut successes = 0;
    let mut send = |command: Command| -> amaterasu_module_sdk::ModuleResult<Response> {
        Ok(match command {
            Command::Request { .. } => Response::Accepted { id: 800 },
            Command::CheckRequest { .. } => Response::Ok,
            Command::TakeResult { .. } => Response::Result {
                payload: payload.clone(),
            },
            Command::ReleaseResult { .. } => {
                releases += 1;
                Response::Ok
            }
            Command::Complete { payload, .. } => {
                if payload["ok"] == true {
                    successes += 1;
                }
                Response::Ok
            }
            _ => Response::Ok,
        })
    };
    for request in 200..240 {
        pipeline.handle(
            "alice",
            request,
            Operation::ObserveCapture { stream: 1 },
            &mut send,
        );
        pipeline.observations.tick(&pipeline.streams, &mut send);
    }
    drop(send);
    assert_eq!(releases, 40);
    assert_eq!(successes, 40);
}

#[test]
fn live_effect_toggle_keeps_the_same_running_stream_and_processing_path() {
    let (mut pipeline, mut runtime, mut plane) = setup();
    let mut operation = open();
    let Operation::Open { configuration, .. } = &mut operation else {
        unreachable!()
    };
    let target = json!({"kind":"stream","host_epoch":"epoch","session_id":"session","stream_id":"stream","generation":1});
    configuration.gpu_processing = Some(
        serde_json::from_value(json!({
            "service":"example.processor/1", "enabled":true,"source_hdr_required":false,
            "settings":{"effect_enabled":false}
        }))
        .unwrap(),
    );
    pipeline.handle("alice", 99, operation, &mut |command| runtime.send(command));
    tick(&mut pipeline, &mut runtime, &mut plane, 5);
    pipeline
        .streams
        .get_mut(&1)
        .unwrap()
        .configuration
        .gpu_processing
        .as_mut()
        .unwrap()
        .live_settings = Some(
        serde_json::from_value(
            json!({"target":target,"provider":"example.processor","revision":"initial"}),
        )
        .unwrap(),
    );
    let mut control = live_settings::Control::default();
    for (index, enabled) in [true, false, true].into_iter().enumerate() {
        let revision = format!("toggle-{index}");
        let response = json!({"status":"succeeded","target":target,"provider":"example.processor",
            "revision":revision,"settings":{"effect_enabled":enabled}});
        let mut send = |command| match command {
            Command::Request { .. } => Ok(Response::Accepted { id: 77 }),
            Command::TakeResult { .. } => Ok(Response::Result {
                payload: response.clone(),
            }),
            Command::ReleaseResult { .. } => Ok(Response::Ok),
            _ => unreachable!(),
        };
        pipeline
            .streams
            .get_mut(&1)
            .unwrap()
            .live_settings_next_poll = Instant::now();
        control.tick(
            &mut pipeline.streams,
            "epoch",
            Some("replacement.lifecycle/1"),
            &mut plane,
            &mut send,
        );
        control.tick(
            &mut pipeline.streams,
            "epoch",
            Some("replacement.lifecycle/1"),
            &mut plane,
            &mut send,
        );
        assert_eq!(pipeline.streams.len(), 1);
        let stream = &pipeline.streams[&1];
        assert_eq!(stream.stage, Stage::Running);
        let selection = stream.configuration.gpu_processing.as_ref().unwrap();
        assert!(selection.enabled, "the processing path stays admitted");
        assert_eq!(selection.live_settings.as_ref().unwrap().revision, revision);
        assert_eq!(
            plane.gpu_updates.last(),
            Some(&(1, json!({"effect_enabled":enabled})))
        );
    }
}

#[test]
fn live_gpu_settings_require_matching_active_target_and_only_record_success() {
    let (mut pipeline, mut runtime, mut plane) = setup();
    let mut operation = open();
    let Operation::Open { configuration, .. } = &mut operation else {
        unreachable!()
    };
    let target = json!({"kind":"stream","host_epoch":"epoch","session_id":"session","stream_id":"stream","generation":1});
    configuration.gpu_processing = Some(
        serde_json::from_value(json!({
            "service":"example.processor/1", "enabled":true, "source_hdr_required":false,
            "settings":{"strength":1}
        }))
        .unwrap(),
    );
    pipeline.handle("alice", 99, operation, &mut |command| runtime.send(command));
    tick(&mut pipeline, &mut runtime, &mut plane, 5);
    assert_eq!(pipeline.streams[&1].stage, Stage::Running);
    pipeline
        .streams
        .get_mut(&1)
        .unwrap()
        .configuration
        .gpu_processing
        .as_mut()
        .unwrap()
        .live_settings = Some(
        serde_json::from_value(
            json!({"target":target,"provider":"example.processor","revision":"old"}),
        )
        .unwrap(),
    );
    let mut control = live_settings::Control::default();
    let mut response = json!({"status":"succeeded","target":target,"provider":"example.processor","revision":"new","settings":{"strength":2}});
    let mut send = |command| match command {
        Command::Request { .. } => Ok(Response::Accepted { id: 77 }),
        Command::TakeResult { .. } => Ok(Response::Result {
            payload: response.clone(),
        }),
        Command::ReleaseResult { .. } => Ok(Response::Ok),
        Command::Log { .. } => Ok(Response::Ok),
        _ => unreachable!(),
    };
    // A failed provider update does not advance the accepted revision.
    plane.gpu_update_failure = true;
    pipeline
        .streams
        .get_mut(&1)
        .unwrap()
        .live_settings_next_poll = Instant::now();
    control.tick(
        &mut pipeline.streams,
        "epoch",
        Some("replacement.lifecycle/1"),
        &mut plane,
        &mut send,
    );
    control.tick(
        &mut pipeline.streams,
        "epoch",
        Some("replacement.lifecycle/1"),
        &mut plane,
        &mut send,
    );
    assert_eq!(
        pipeline.streams[&1]
            .configuration
            .gpu_processing
            .as_ref()
            .unwrap()
            .live_settings
            .as_ref()
            .unwrap()
            .revision,
        "old"
    );
    plane.gpu_update_failure = false;
    pipeline
        .streams
        .get_mut(&1)
        .unwrap()
        .live_settings_next_poll = Instant::now();
    control.tick(
        &mut pipeline.streams,
        "epoch",
        Some("replacement.lifecycle/1"),
        &mut plane,
        &mut send,
    );
    control.tick(
        &mut pipeline.streams,
        "epoch",
        Some("replacement.lifecycle/1"),
        &mut plane,
        &mut send,
    );
    assert_eq!(
        pipeline.streams[&1]
            .configuration
            .gpu_processing
            .as_ref()
            .unwrap()
            .live_settings
            .as_ref()
            .unwrap()
            .revision,
        "new"
    );
    response["target"]["generation"] = json!(2);
    response["revision"] = json!("newer");
    let mut send = |command| match command {
        Command::Request { .. } => Ok(Response::Accepted { id: 78 }),
        Command::TakeResult { .. } => Ok(Response::Result {
            payload: response.clone(),
        }),
        Command::ReleaseResult { .. } => Ok(Response::Ok),
        _ => unreachable!(),
    };
    pipeline
        .streams
        .get_mut(&1)
        .unwrap()
        .live_settings_next_poll = Instant::now();
    control.tick(
        &mut pipeline.streams,
        "epoch",
        Some("replacement.lifecycle/1"),
        &mut plane,
        &mut send,
    );
    control.tick(
        &mut pipeline.streams,
        "epoch",
        Some("replacement.lifecycle/1"),
        &mut plane,
        &mut send,
    );
    assert_eq!(plane.gpu_updates.len(), 2);
    assert_eq!(
        pipeline.streams[&1]
            .configuration
            .gpu_processing
            .as_ref()
            .unwrap()
            .live_settings
            .as_ref()
            .unwrap()
            .revision,
        "new"
    );
    response["target"]["generation"] = json!(1);
    plane.gpu_update_internal = true;
    let mut send = |command| match command {
        Command::Request { .. } => Ok(Response::Accepted { id: 79 }),
        Command::TakeResult { .. } => Ok(Response::Result {
            payload: response.clone(),
        }),
        Command::ReleaseResult { .. } => Ok(Response::Ok),
        _ => unreachable!(),
    };
    pipeline
        .streams
        .get_mut(&1)
        .unwrap()
        .live_settings_next_poll = Instant::now();
    control.tick(
        &mut pipeline.streams,
        "epoch",
        Some("replacement.lifecycle/1"),
        &mut plane,
        &mut send,
    );
    assert_eq!(pipeline.streams[&1].stage, Stage::FindEncoder);
    assert_eq!(
        pipeline.streams[&1].error,
        Some("gpu_processor_update_internal")
    );

    // A lost admission reply is reconciled using the same operation ID on shutdown.
    pipeline.streams.get_mut(&1).unwrap().stage = Stage::Running;
    pipeline
        .streams
        .get_mut(&1)
        .unwrap()
        .live_settings_next_poll = Instant::now();
    let mut first_operation = String::new();
    control.tick(
        &mut pipeline.streams,
        "epoch",
        Some("replacement.lifecycle/1"),
        &mut plane,
        &mut |command| {
            let Command::Request { operation_id, .. } = command else {
                unreachable!()
            };
            first_operation = operation_id;
            Err("lost admission".into())
        },
    );
    let mut retired = Vec::new();
    control.shutdown(&mut |command| match command {
        Command::Request { operation_id, .. } => {
            assert_eq!(operation_id, first_operation);
            Ok(Response::Accepted { id: 80 })
        }
        Command::Cancel { request } => {
            retired.push(("cancel", request));
            Ok(Response::Ok)
        }
        Command::ReleaseResult { request } => {
            retired.push(("release", request));
            Ok(Response::Ok)
        }
        _ => unreachable!(),
    });
    assert_eq!(retired, [("cancel", 80), ("release", 80)]);
}

fn named_source_observation(width: u32, height: u32) -> Value {
    json!({"version":1,"protocol":"wayland-wl-output","compositor_id":"ab".repeat(32),
        "registry_global":17,"output_name":"Virtual-12","width":width,"height":height,"refresh_millihz":60000})
}

fn scaled_pipewire_open(width: u32, height: u32) -> Operation {
    let mut operation = open();
    let Operation::Open {
        capture_provider,
        output,
        configuration,
        ..
    } = &mut operation
    else {
        unreachable!()
    };
    *capture_provider = CaptureProvider::Pipewire;
    *output = "kwin:Virtual-12".into();
    configuration.width = width;
    configuration.height = height;
    operation
}

#[test]
fn pipewire_source_geometry_is_independent_of_each_encoded_image_and_touch_fit() {
    for (
        source_width,
        source_height,
        logical_width,
        logical_height,
        width,
        height,
        left,
        top,
        content_width,
        content_height,
    ) in [
        (2560, 1440, 2560, 1440, 1920, 1080, 0, 0, 1920, 1080),
        (2560, 1440, 2560, 1440, 1920, 1200, 0, 60, 1920, 1080),
        (1080, 1920, 1080, 1920, 1920, 1080, 656, 0, 607, 1080),
        (2560, 1440, 1463, 823, 1920, 1200, 0, 60, 1920, 1080),
    ] {
        let (mut pipeline, mut runtime, mut plane) =
            setup_with_providers([CaptureProvider::Pipewire].into());
        let geometry = CaptureGeometry::new(
            DesktopRect::new(0, 0, logical_width, logical_height).unwrap(),
            DesktopRect::new(0, 0, logical_width, logical_height).unwrap(),
        )
        .unwrap();
        runtime.capture_geometry = Some(json!(geometry));
        runtime.capture_source_observation =
            Some(named_source_observation(source_width, source_height));
        plane.owned_geometry = Some(geometry);
        pipeline.handle(
            "alice",
            99,
            scaled_pipewire_open(width, height),
            &mut |command| runtime.send(command),
        );
        tick(&mut pipeline, &mut runtime, &mut plane, 4);
        let opened = &runtime.completed[0].1;
        assert_eq!(opened["state"], "running", "{opened}");
        assert_eq!(opened["desktop_geometry"], json!(geometry));
        assert_eq!(
            opened["touch_port"],
            json!({"width":width,"height":height,
            "logical_width":logical_width,"logical_height":logical_height,"client_offset_x":left as f32,"client_offset_y":top as f32,
            "content_width":content_width,"content_height":content_height})
        );
        let encoder_open = runtime
            .commands
            .iter()
            .find_map(|command| match command {
                Command::Request {
                    service, payload, ..
                } if service == ENCODE && payload["action"] == "open" => Some(payload),
                _ => None,
            })
            .unwrap();
        assert_eq!(encoder_open["configuration"]["width"], width);
        assert_eq!(encoder_open["configuration"]["height"], height);
        let stream = pipeline.streams.get_mut(&1).unwrap();
        assert_eq!(
            stream.source_observation.as_ref().unwrap().width,
            source_width
        );
        // Other providers retain their existing geometry/encoder-size contract.
        stream.provider = CaptureProvider::Vkms;
        assert_eq!(
            verify_stream_geometry(&mut plane, stream),
            Err("capture_geometry_changed")
        );
    }
}

#[test]
fn pipewire_scaled_mapping_rejects_forged_source_and_changed_geometry() {
    for mismatch in ["name", "extent", "zero", "touch"] {
        let (mut pipeline, mut runtime, mut plane) =
            setup_with_providers([CaptureProvider::Pipewire].into());
        let geometry = CaptureGeometry::new(
            DesktopRect::new(0, 0, 2560, 1440).unwrap(),
            DesktopRect::new(0, 0, 2560, 1440).unwrap(),
        )
        .unwrap();
        runtime.capture_geometry = Some(json!(geometry));
        let mut observation = named_source_observation(2560, 1440);
        match mismatch {
            "name" => observation["output_name"] = json!("Virtual-13"),
            "extent" => observation["height"] = json!(1600),
            "zero" => observation["width"] = json!(0),
            "touch" => {
                runtime.capture_touch_surface = Some(
                    json!({"width":1920,"height":1080,"logical_width":2560,"logical_height":1440}),
                )
            }
            _ => unreachable!(),
        }
        runtime.capture_source_observation = Some(observation);
        plane.owned_geometry = Some(geometry);
        pipeline.handle(
            "alice",
            99,
            scaled_pipewire_open(1920, 1080),
            &mut |command| runtime.send(command),
        );
        tick(&mut pipeline, &mut runtime, &mut plane, 8);
        assert_ne!(runtime.completed[0].1["state"], "running");
        assert!(!runtime.commands.iter().any(|command| matches!(command,Command::Request {service,payload,..} if service==ENCODE && payload["action"]=="open")));
    }
    let (mut pipeline, mut runtime, mut plane) =
        setup_with_providers([CaptureProvider::Pipewire].into());
    let geometry = CaptureGeometry::new(
        DesktopRect::new(0, 0, 2560, 1440).unwrap(),
        DesktopRect::new(0, 0, 2560, 1440).unwrap(),
    )
    .unwrap();
    runtime.capture_geometry = Some(json!(geometry));
    runtime.capture_source_observation = Some(named_source_observation(2560, 1440));
    plane.owned_geometry = Some(geometry);
    pipeline.handle(
        "alice",
        99,
        scaled_pipewire_open(1920, 1080),
        &mut |command| runtime.send(command),
    );
    tick(&mut pipeline, &mut runtime, &mut plane, 4);
    assert_eq!(runtime.completed[0].1["state"], "running");
    let changed = CaptureGeometry::new(
        DesktopRect::new(0, 0, 2560, 1600).unwrap(),
        DesktopRect::new(0, 0, 2560, 1600).unwrap(),
    )
    .unwrap();
    plane.owned_geometry = Some(changed);
    pipeline.streams.get_mut(&1).unwrap().next_frame = Instant::now();
    tick(&mut pipeline, &mut runtime, &mut plane, 1);
    assert_eq!(pipeline.streams[&1].error, Some("capture_geometry_changed"));
}

#[test]
fn capture_source_context_binds_signed_route_and_preserves_legacy_open_schema() {
    use amaterasu_module_sdk::capture::{SourceCaptureContext, SourceClass};
    let context = SourceCaptureContext {
        route_key: "approved.desktop".into(),
        source_mode: None,
    };
    let routes = [(
        context.route_key.clone(),
        crate::model::SourcePreflightRoute {
            provider: CaptureProvider::Dxgi,
            source_class: SourceClass::DesktopOutput,
        },
    )]
    .into();
    assert!(matches!(
        capture_open::select(Some(&context), CaptureProvider::Wgc, "display-1", &routes),
        Err("source_route_provider_mismatch")
    ));
    assert!(matches!(
        capture_open::select(
            Some(&context),
            CaptureProvider::Dxgi,
            "display-1",
            &BTreeMap::new()
        ),
        Err("source_route_unselected")
    ));
    let mut plane = FakePlane::default();
    let legacy = open_configuration();
    assert_eq!(
        capture_open::format(
            None,
            CaptureProvider::Dxgi,
            "display-1",
            &legacy,
            &mut plane
        ),
        Ok(capture_open::FormatProgress::Ready(None))
    );
    assert!(plane.source_queries.is_empty());
    let selection =
        capture_open::select(Some(&context), CaptureProvider::Dxgi, "display-1", &routes).unwrap();
    assert_eq!(
        capture_open::format(
            selection.as_ref(),
            CaptureProvider::Dxgi,
            "display-1",
            &legacy,
            &mut plane
        ),
        Ok(capture_open::FormatProgress::Ready(None))
    );
    assert_eq!(
        plane.source_queries[0].1.source_class,
        SourceClass::DesktopOutput
    );
    assert_eq!(
        plane.source_queries[0].1.route.as_deref(),
        Some("display-1")
    );
    assert!(matches!(
        capture_open::format(
            selection.as_ref(),
            CaptureProvider::Wgc,
            "display-1",
            &legacy,
            &mut plane
        ),
        Err("source_route_provider_mismatch")
    ));
}

#[test]
fn capture_source_preflight_rejects_unknown_ten_bit_or_retargeted_and_unready_sources() {
    use amaterasu_module_sdk::capture::{SourceCaptureContext, SourceClass};
    let context = SourceCaptureContext {
        route_key: "desktop".into(),
        source_mode: None,
    };
    let routes = [(
        context.route_key.clone(),
        crate::model::SourcePreflightRoute {
            provider: CaptureProvider::Dxgi,
            source_class: SourceClass::DesktopOutput,
        },
    )]
    .into();
    let selection =
        capture_open::select(Some(&context), CaptureProvider::Dxgi, "display-1", &routes).unwrap();
    let mut config = open_configuration();
    config.video_stream_format = amaterasu_module_sdk::VideoStreamFormat {
        codec: amaterasu_module_sdk::VideoCodec::Hevc,
        bit_depth: 10,
        chroma_sampling: Default::default(),
        dynamic_range: amaterasu_module_sdk::DynamicRange::Sdr,
    };
    assert_eq!(
        capture_open::format(
            None,
            CaptureProvider::Dxgi,
            "display-1",
            &config,
            &mut FakePlane::default()
        ),
        Err("capture_source_route_required")
    );
    for (mutation, expected) in [
        ("echo", "invalid_capture_source_preflight"),
        ("legacy", "invalid_capture_source_preflight"),
        ("unavailable", "capture_source_not_ready"),
        ("unsupported", "capture_source_preflight_unavailable"),
    ] {
        let mut plane = FakePlane {
            source_response_mutation: Some(mutation),
            ..FakePlane::default()
        };
        assert_eq!(
            capture_open::format(
                selection.as_ref(),
                CaptureProvider::Dxgi,
                "display-1",
                &config,
                &mut plane
            ),
            Err(expected)
        );
        assert_eq!(plane.source_queries.len(), 1);
    }
    // An opaque selector can declare its actual format without accepting a new
    // Open field (for example a synthetic P010 descriptor).
    assert_eq!(
        capture_open::format(
            selection.as_ref(),
            CaptureProvider::Dxgi,
            "display-1",
            &config,
            &mut FakePlane::default()
        ),
        Ok(capture_open::FormatProgress::Ready(None))
    );
}

#[test]
fn sdr_processing_source_does_not_inherit_hdr_output_depth() {
    let mut configuration = open_configuration();
    configuration.video_stream_format = amaterasu_module_sdk::VideoStreamFormat {
        codec: amaterasu_module_sdk::VideoCodec::Hevc,
        bit_depth: 10,
        chroma_sampling: Default::default(),
        dynamic_range: amaterasu_module_sdk::DynamicRange::Hdr,
    };
    configuration.gpu_processing = Some(crate::model::GpuProcessing {
        service: "amaterasu.rtx-hdr/1".into(),
        enabled: true,
        source_hdr_required: false,
        settings: serde_json::Map::new(),
        live_settings: None,
    });
    let mut plane = FakePlane::default();
    assert_eq!(
        capture_open::format(
            None,
            CaptureProvider::Vkms,
            "kwin:Virtual-1",
            &configuration,
            &mut plane
        ),
        Ok(capture_open::FormatProgress::Ready(None))
    );
    assert!(plane.source_queries.is_empty());
    configuration.video_stream_format.dynamic_range = amaterasu_module_sdk::DynamicRange::Sdr;
    assert_eq!(
        capture_open::format(
            None,
            CaptureProvider::Vkms,
            "kwin:Virtual-1",
            &configuration,
            &mut plane
        ),
        Err("capture_source_route_required")
    );
    configuration.video_stream_format.dynamic_range = amaterasu_module_sdk::DynamicRange::Hdr;
    configuration
        .gpu_processing
        .as_mut()
        .unwrap()
        .source_hdr_required = true;
    assert_eq!(
        capture_open::format(
            None,
            CaptureProvider::Vkms,
            "kwin:Virtual-1",
            &configuration,
            &mut plane
        ),
        Err("capture_source_route_required")
    );
    configuration.gpu_processing.as_mut().unwrap().enabled = false;
    configuration
        .gpu_processing
        .as_mut()
        .unwrap()
        .source_hdr_required = false;
    assert_eq!(
        capture_open::format(
            None,
            CaptureProvider::Vkms,
            "kwin:Virtual-1",
            &configuration,
            &mut plane
        ),
        Err("capture_source_route_required")
    );
    configuration.gpu_processing = None;
    configuration.video_stream_format.dynamic_range = amaterasu_module_sdk::DynamicRange::Sdr;
    assert_eq!(
        capture_open::format(
            None,
            CaptureProvider::Vkms,
            "kwin:Virtual-1",
            &configuration,
            &mut plane
        ),
        Err("capture_source_route_required")
    );
}

#[test]
fn hdr_processing_opens_legacy_sdr_capture_after_encoder_probe() {
    let (mut pipeline, mut runtime, mut plane) = setup();
    let mut operation = open();
    let Operation::Open { configuration, .. } = &mut operation else {
        unreachable!()
    };
    configuration.video_stream_format = amaterasu_module_sdk::VideoStreamFormat {
        codec: amaterasu_module_sdk::VideoCodec::Hevc,
        bit_depth: 10,
        chroma_sampling: Default::default(),
        dynamic_range: amaterasu_module_sdk::DynamicRange::Hdr,
    };
    configuration.color_mode = amaterasu_media::ColorMode::Bt709Full;
    configuration.gpu_processing = Some(crate::model::GpuProcessing {
        service: "amaterasu.rtx-hdr/1".into(),
        enabled: true,
        source_hdr_required: false,
        settings: serde_json::Map::new(),
        live_settings: None,
    });
    pipeline.handle("alice", 99, operation, &mut |command| runtime.send(command));
    tick(&mut pipeline, &mut runtime, &mut plane, 20);
    assert!(matches!(pipeline.streams[&1].stage, Stage::Running));
    assert!(runtime.commands.iter().any(|command| matches!(command,
        Command::Request { service, payload, .. } if service == ENCODE && payload["action"] == "probe")));
    assert!(runtime.commands.iter().any(|command| matches!(command,
        Command::Request { service, payload, .. } if service == CAPTURE && payload["action"] == "open" && payload.get("source_format").is_none())));
    assert!(plane.gpu_configurations[0].1.is_some());
}

#[test]
fn hdr_processing_opens_owned_vkms_capture_with_legacy_source_contract() {
    let (mut pipeline, mut runtime, mut plane) =
        setup_with_providers([CaptureProvider::Pipewire, CaptureProvider::Vkms].into());
    plane.dmabuf_ready = true;
    plane.owned_geometry = Some(
        CaptureGeometry::new(
            DesktopRect::new(0, 0, 1920, 1080).unwrap(),
            DesktopRect::new(0, 0, 1920, 1080).unwrap(),
        )
        .unwrap(),
    );
    let identity = EncoderIdentity {
        clsid: "amaterasu.hardware.nvenc-cuda.hevc".into(),
        hardware_url: Some("pci:0000:01:00.0".into()),
        friendly_name: "NVENC HEVC".into(),
    };
    runtime.encoder_enumeration_override = Some(json!({"ok":true,"enabled":true,"encoders":[{
        "identity":identity,"name":"NVENC","codec":"hevc","hardware":true,
        "vendor_id":4318,"inputs":["cpu","dmabuf"]
    }]}));
    let mut operation = auto_open();
    let Operation::Open {
        configuration,
        capture_provider,
        output,
        ..
    } = &mut operation
    else {
        unreachable!()
    };
    *capture_provider = CaptureProvider::Pipewire;
    *output = "kwin:Virtual-1".into();
    configuration.video_stream_format = amaterasu_module_sdk::VideoStreamFormat {
        codec: amaterasu_module_sdk::VideoCodec::Hevc,
        bit_depth: 10,
        chroma_sampling: Default::default(),
        dynamic_range: amaterasu_module_sdk::DynamicRange::Hdr,
    };
    configuration.color_mode = amaterasu_media::ColorMode::Bt709Full;
    configuration.gpu_processing = Some(crate::model::GpuProcessing {
        service: "amaterasu.rtx-hdr/1".into(),
        enabled: true,
        source_hdr_required: false,
        settings: serde_json::Map::new(),
        live_settings: None,
    });
    pipeline.handle("alice", 99, operation, &mut |command| runtime.send(command));
    tick(&mut pipeline, &mut runtime, &mut plane, 20);
    assert!(
        matches!(pipeline.streams[&1].stage, Stage::Running),
        "stage {:?}, requests {:?}",
        pipeline.streams[&1].stage,
        runtime.commands
    );
    assert!(runtime.commands.iter().any(|command| matches!(command,
        Command::Request { service, payload, .. } if service == CaptureProvider::Vkms.service()
            && payload["action"] == "open" && payload["output"] == "kwin:Virtual-1"
            && payload.get("source_format").is_none())));
}

#[test]
fn managed_ten_bit_capture_preflights_without_auxiliary_route_context() {
    for dynamic_range in [
        amaterasu_module_sdk::DynamicRange::Sdr,
        amaterasu_module_sdk::DynamicRange::Hdr,
    ] {
        let (mut pipeline, mut runtime, mut plane) =
            setup_with_providers([CaptureProvider::Pipewire, CaptureProvider::Vkms].into());
        plane.dmabuf_ready = true;
        plane.owned_geometry = Some(
            CaptureGeometry::new(
                DesktopRect::new(0, 0, 1920, 1080).unwrap(),
                DesktopRect::new(0, 0, 1920, 1080).unwrap(),
            )
            .unwrap(),
        );
        let identity = EncoderIdentity {
            clsid: "amaterasu.hardware.nvenc-cuda.hevc".into(),
            hardware_url: Some("pci:0000:01:00.0".into()),
            friendly_name: "NVENC HEVC".into(),
        };
        runtime.encoder_enumeration_override = Some(json!({"ok":true,"enabled":true,"encoders":[{
            "identity":identity,"name":"NVENC","codec":"hevc","hardware":true,
            "vendor_id":4318,"inputs":["cpu","dmabuf"]
        }]}));
        let mut operation = auto_open();
        let Operation::Open {
            configuration,
            capture_provider,
            output,
            ..
        } = &mut operation
        else {
            unreachable!()
        };
        *capture_provider = CaptureProvider::Pipewire;
        *output = "kwin:Virtual-1".into();
        configuration.video_stream_format = amaterasu_module_sdk::VideoStreamFormat {
            codec: amaterasu_module_sdk::VideoCodec::Hevc,
            bit_depth: 10,
            chroma_sampling: Default::default(),
            dynamic_range,
        };
        configuration.color_mode = amaterasu_media::ColorMode::Bt709Full;
        configuration.gpu_processing = None;
        pipeline.handle("alice", 99, operation, &mut |command| runtime.send(command));
        tick(&mut pipeline, &mut runtime, &mut plane, 20);
        assert!(
            matches!(pipeline.streams[&1].stage, Stage::Running),
            "stage {:?}, requests {:?}",
            pipeline.streams[&1].stage,
            runtime.commands
        );
        assert!(runtime.commands.iter().any(|command| matches!(command,
        Command::Request { service, payload, .. } if service == CaptureProvider::Vkms.service()
            && payload["action"] == "open" && payload["output"] == "kwin:Virtual-1"
            && payload.get("source_format").is_none())));
        assert_eq!(plane.source_queries.len(), 1);
        let (provider, query) = &plane.source_queries[0];
        assert_eq!(*provider, CaptureProvider::Vkms);
        assert_eq!(
            query.source_class,
            amaterasu_module_sdk::capture::SourceClass::ManagedOutput
        );
        assert_eq!(query.route.as_deref(), Some("kwin:Virtual-1"));
        assert_eq!(query.mode.bit_depth, Some(10));
        assert_eq!(
            query.mode.hdr,
            dynamic_range == amaterasu_module_sdk::DynamicRange::Hdr
        );
    }
}

#[test]
fn capture_source_format_uses_processing_input_range_and_frozen_native_mode() {
    use amaterasu_module_sdk::{
        DynamicRange,
        capture::{SourceCaptureContext, SourceClass, SourceFormat, SourceMode},
    };
    let context = SourceCaptureContext {
        route_key: "desktop".into(),
        source_mode: Some(SourceMode {
            width: 2560,
            height: 1440,
            refresh_millihz: 120_000,
            hdr: true,
            bit_depth: None,
        }),
    };
    let routes = [(
        context.route_key.clone(),
        crate::model::SourcePreflightRoute {
            provider: CaptureProvider::Dxgi,
            source_class: SourceClass::DesktopOutput,
        },
    )]
    .into();
    let selection =
        capture_open::select(Some(&context), CaptureProvider::Dxgi, "display-1", &routes).unwrap();
    let mut config = open_configuration(); // H264 8-bit SDR output
    config.gpu_processing = Some(crate::model::GpuProcessing {
        service: "example.processing/1".into(),
        enabled: true,
        source_hdr_required: true,
        settings: serde_json::Map::new(),
        live_settings: None,
    });
    let mut plane = FakePlane {
        source_format_open: true,
        ..FakePlane::default()
    };
    assert_eq!(
        capture_open::format(
            selection.as_ref(),
            CaptureProvider::Dxgi,
            "display-1",
            &config,
            &mut plane
        ),
        Ok(capture_open::FormatProgress::Ready(Some(SourceFormat {
            bit_depth: 10,
            dynamic_range: DynamicRange::Hdr
        })))
    );
    assert_eq!(
        plane.source_queries[0].1.mode,
        SourceMode {
            bit_depth: Some(10),
            ..context.source_mode.unwrap()
        }
    );
    config.gpu_processing = None;
    assert_eq!(
        capture_open::format(
            selection.as_ref(),
            CaptureProvider::Dxgi,
            "display-1",
            &config,
            &mut plane
        ),
        Err("capture_source_format_mismatch")
    );
    assert_eq!(plane.source_queries.len(), 1);
}

#[test]
fn selected_capture_context_failure_prevents_open_and_cannot_be_replayed_with_another_route() {
    use amaterasu_module_sdk::capture::SourceClass;
    for mutation in ["echo", "unsupported", "unavailable"] {
        let (mut pipeline, mut runtime, mut plane) = setup();
        pipeline.source_preflight_routes.insert(
            "desktop".into(),
            crate::model::SourcePreflightRoute {
                provider: CaptureProvider::Dxgi,
                source_class: SourceClass::DesktopOutput,
            },
        );
        plane.source_response_mutation = Some(mutation);
        let request = json!({"action":"open","operation_id":"bound-source","output":"display-1","capture_provider":"dxgi","encoder":encoder_identity(),"configuration":open_configuration(),"source_capture_context":{"route_key":"desktop"}});
        pipeline.handle(
            "alice",
            99,
            serde_json::from_value(request.clone()).unwrap(),
            &mut |command| runtime.send(command),
        );
        tick(&mut pipeline, &mut runtime, &mut plane, 20);
        assert_eq!(runtime.open_effects, 0);
        assert_eq!(plane.source_queries.len(), 1);
        assert!(pipeline.streams.is_empty());
        let mut changed = request;
        changed["source_capture_context"]["route_key"] = json!("other");
        pipeline.source_preflight_routes.insert(
            "other".into(),
            crate::model::SourcePreflightRoute {
                provider: CaptureProvider::Dxgi,
                source_class: SourceClass::DesktopOutput,
            },
        );
        pipeline.handle(
            "alice",
            100,
            serde_json::from_value(changed).unwrap(),
            &mut |command| runtime.send(command),
        );
        assert_eq!(
            runtime.completed.last().unwrap().1["code"],
            "operation_conflict"
        );
    }
}

#[test]
fn the_same_source_format_consumer_accepts_independently_selected_replacement_providers() {
    use amaterasu_module_sdk::capture::{SourceCaptureContext, SourceClass};
    let context = SourceCaptureContext {
        route_key: "replacement".into(),
        source_mode: None,
    };
    for alias in ["acme", "other"] {
        let provider: CaptureProvider = serde_json::from_value(json!(alias)).unwrap();
        let routes = [(
            context.route_key.clone(),
            crate::model::SourcePreflightRoute {
                provider,
                source_class: SourceClass::DesktopOutput,
            },
        )]
        .into();
        let selection =
            capture_open::select(Some(&context), provider, "exact-output", &routes).unwrap();
        let mut plane = FakePlane {
            source_format_open: true,
            ..FakePlane::default()
        };
        let format = capture_open::format(
            selection.as_ref(),
            provider,
            "exact-output",
            &open_configuration(),
            &mut plane,
        )
        .unwrap();
        let capture_open::FormatProgress::Ready(Some(format)) = format else {
            panic!("replacement provider must be ready");
        };
        assert_eq!(format.bit_depth, 8);
        assert_eq!(plane.source_queries[0].0, provider);
        assert_eq!(
            capture_open::format(
                selection.as_ref(),
                provider,
                "other-output",
                &open_configuration(),
                &mut plane
            ),
            Err("capture_source_selector_changed")
        );
        assert_eq!(plane.source_queries.len(), 1);
    }
}

#[cfg(feature = "submitted-extensions")]
fn submitted_extension_stream() -> (Pipeline, Runtime, FakePlane) {
    use amaterasu_contracts::media_profile::{FormatId, VideoProfile};
    let profile = VideoProfile {
        codec: FormatId {
            namespace_id: 7,
            value: 8,
            schema: 1,
        },
        framing: FormatId {
            namespace_id: 7,
            value: 9,
            schema: 1,
        },
        wire_selector: 4,
        payload_type: 100,
        encoding_name: "EXAMPLE".into(),
        media_format: None,
        wire_attributes: Vec::new(),
    };
    let (mut pipeline, mut runtime, mut plane) = setup();
    // Exercise a strict existing capture provider which never negotiated a
    // replacement clock or callback agreement through its Open control schema.
    runtime.omit_capture_contract = true;
    pipeline.unit_service_enabled = true;
    pipeline.source_encoders.insert(
        "fixture".into(),
        crate::model::SourceEncoderRegistration {
            control_service: "example.encode/1".into(),
            native_service: "example.native/1".into(),
            source_ids: [42].into(),
            extension_profiles: vec![profile.clone()],
            submitted: true,
        },
    );
    pipeline.encoder_consumers.insert("fixture".into());
    let mut configuration = open_configuration();
    configuration.extension_profile = Some(profile);
    pipeline.handle(
        "alice",
        91,
        Operation::OpenWithOptions {
            specification: Box::new(crate::model::OpenSpec {
                capture_binding: None,
                packet_boundaries: true,
                operation_id: None,
                provider: CaptureProvider::Dxgi,
                auto_capture: false,
                constant_rate: false,
                wgc_pacing_smoothing: false,
                minimum_fps_target: 0.0,
                output: "display-1".into(),
                encoder: EncoderSelection::Identity(encoder_identity()),
                encoder_provider: Some("fixture".into()),
                source_id: Some(42),
                encoder_options: None,
                source_capture_context: None,
                configuration,
            }),
        },
        &mut |command| runtime.send(command),
    );
    tick(&mut pipeline, &mut runtime, &mut plane, 12);
    assert_eq!(pipeline.streams[&1].stage, Stage::Running);
    (pipeline, runtime, plane)
}

#[test]
#[cfg(feature = "submitted-extensions")]
fn submitted_extension_keeps_capture_and_closes_it_after_encoder_retirement() {
    let (mut pipeline, mut runtime, mut plane) = submitted_extension_stream();
    assert!(runtime.commands.iter().any(|command| matches!(command,Command::Request{service,payload,..} if service==CAPTURE && payload["action"]=="open")));
    assert!(
        runtime
            .commands
            .iter()
            .filter_map(|command| match command {
                Command::Request {
                    service, payload, ..
                } if service == CAPTURE && payload["action"] == "open" => Some(payload),
                _ => None,
            })
            .all(|payload| payload.get("resource_capture_clock").is_none()
                && payload.get("resource_callback_contract").is_none())
    );
    assert_eq!(plane.source_starts, [(1, 51, 42)]);
    assert!(plane.frame_paths.contains(&FramePath::Generic));
    pipeline.handle(
        "alice",
        92,
        Operation::Close { stream: 1 },
        &mut |command| runtime.send(command),
    );
    tick(&mut pipeline, &mut runtime, &mut plane, 20);
    assert!(runtime.commands.iter().any(|command| matches!(command,Command::Request{service,payload,..} if service==CAPTURE && payload["action"]=="close")));
}

#[test]
fn startup_status_waits_for_real_keyframe_output_and_rejects_later_failure() {
    use amaterasu_media::{CODEC_H264, EncodedPacket, FLAG_END_OF_ACCESS_UNIT, FLAG_KEYFRAME};
    use amaterasu_module_sdk::abi::STATUS_OK;
    let (mut pipeline, mut runtime, mut plane) = setup();
    let mut operation = open();
    if let Operation::Open {
        packet_boundaries, ..
    } = &mut operation
    {
        *packet_boundaries = true;
    }
    pipeline.handle("alice", 100, operation, &mut |command| {
        runtime.send(command)
    });
    tick(&mut pipeline, &mut runtime, &mut plane, 20);
    assert_eq!(pipeline.streams[&1].stage, Stage::Running);
    assert!(
        pipeline.streams[&1].submitted > 0,
        "encoder admission is not output proof"
    );
    pipeline.handle(
        "alice",
        200,
        Operation::Status { stream: Some(1) },
        &mut |command| runtime.send(command),
    );
    let status = &runtime.completed.last().unwrap().1["streams"][0];
    assert_eq!(status["startup_frame_readiness"], true);
    assert_eq!(status["startup_frame_ready"], false);
    let byte = [1];
    let first = EncodedPacket {
        codec: CODEC_H264,
        flags: FLAG_KEYFRAME,
        data: byte.as_ptr(),
        len: 1,
        timestamp_us: 1,
        sequence: 1,
    };
    assert_eq!(
        unsafe { pipeline.queues.lock().unwrap().push(1, &first) },
        STATUS_OK
    );
    tick(&mut pipeline, &mut runtime, &mut plane, 1);
    assert_eq!(
        pipeline.streams[&1].response(1)["startup_frame_ready"],
        false
    );
    let last = EncodedPacket {
        flags: FLAG_END_OF_ACCESS_UNIT,
        ..first
    };
    assert_eq!(
        unsafe { pipeline.queues.lock().unwrap().push(1, &last) },
        STATUS_OK
    );
    tick(&mut pipeline, &mut runtime, &mut plane, 1);
    assert_eq!(
        pipeline.streams[&1].response(1)["startup_frame_ready"],
        true
    );
    plane.failure_code = Some("capture_closed");
    tick(&mut pipeline, &mut runtime, &mut plane, 2);
    assert_ne!(
        pipeline
            .streams
            .get(&1)
            .map(|stream| stream.response(1)["startup_frame_ready"].clone()),
        Some(json!(true))
    );
}

#[test]
fn ordinary_open_uses_the_composed_default_encoder() {
    let mut runtime = Runtime::default();
    let mut plane = FakePlane::default();
    let mut pipeline = Pipeline::new(
        Settings {
            enabled: true,
            capture_providers: [CaptureProvider::Dxgi].into(),
            encoder_provider: "example.encode/1".into(),
            ..Settings::default()
        },
        "replacement".into(),
        Arc::new(Mutex::new(Queues::default())),
    );

    pipeline.handle("alice", 99, open(), &mut |command| runtime.send(command));
    tick(&mut pipeline, &mut runtime, &mut plane, 8);

    assert!(matches!(pipeline.streams[&1].stage, Stage::Running));
    assert!(runtime.commands.iter().any(|command| matches!(
        command, Command::Request { service, payload, .. }
            if service == "example.encode/1" && payload["action"] == "open"
    )));
    assert!(!runtime.commands.iter().any(|command| matches!(
        command, Command::Request { service, .. } if service == ENCODE
    )));
}
