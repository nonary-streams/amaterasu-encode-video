//! Managed capture-to-encode coordination with bounded native packet delivery.
mod encoder_catalog;
mod frame_trace;
mod model;
mod native;
mod pipeline;
mod plane;
mod queue;
mod rpc;
mod source_preflight;

#[cfg(feature = "test-support")]
pub mod test_support;

use amaterasu_module_sdk::{Command, ManagedModule, ModuleResult, Response, RuntimeClient};
use model::{Operation, Settings, error};
use pipeline::Pipeline;
use plane::{GeometryProgress, NativePlane, Plane, Progress, Pump};
use std::sync::{Arc, Mutex};

pub const SERVICE: &str = amaterasu_module_sdk::video::DEFAULT_CONTROL_SERVICE;

struct Disabled;

impl Plane for Disabled {
    fn verify_geometry(
        &mut self,
        _: model::CaptureProvider,
        _: u64,
        _: Option<amaterasu_media::CaptureGeometry>,
    ) -> Result<GeometryProgress, &'static str> {
        Err("disabled")
    }

    fn pump(&mut self, _: Pump<'_>) -> Result<Progress, &'static str> {
        Err("disabled")
    }
    fn drain(&mut self, _: u64) -> Result<bool, &'static str> {
        Err("disabled")
    }
}

pub struct Video {
    runtime: RuntimeClient,
    pipeline: Pipeline,
    plane: Box<dyn Plane>,
    _factory: Box<native::Factory>,
    source_preflight: source_preflight::SourcePreflight,
    _unit_factory: Option<Box<native::unit::Factory>>,
    encoder_catalog: encoder_catalog::Catalog,
}

impl ManagedModule for Video {
    fn start(runtime: RuntimeClient) -> ModuleResult<Self> {
        let Response::Result { payload } = runtime.send(Command::GetSettings {})? else {
            return Err("video settings unavailable".into());
        };
        let mut settings: Settings =
            serde_json::from_value(payload).map_err(|_| "invalid video settings")?;
        let service = if let Some(composition) = runtime.processing_composition()? {
            configure_processing(&mut settings, &composition)?
        } else {
            SERVICE.to_owned()
        };
        settings.validate()?;
        let source_preflight = source_preflight::SourcePreflight::new(&settings);
        let frame_trace =
            frame_trace::FrameTrace::new(amaterasu_module_sdk::trace::Tracer::bind(&runtime));
        let mut queues = queue::Queues::default();
        queues.trace_frames(frame_trace);
        let queues = Arc::new(Mutex::new(queues));
        let (plane, unavailable_extensions): (Box<dyn Plane>, _) = if settings.enabled {
            let plane = NativePlane::bind(
                &runtime,
                queues.clone(),
                &settings.resolved_providers(),
                &settings.encoder_provider,
                &settings.external_encoder_providers,
                &settings.source_encoder_providers,
                &settings.external_encoder_consumers,
                settings.cpu_processor_service.as_deref(),
                settings.gpu_processor_service.as_deref(),
            )?
            .with_cpu_frame_fit(
                &runtime,
                settings.cpu_frame_fit_capture,
                settings.cpu_frame_fit_service.as_deref(),
            )
            .with_resource_processor(&runtime, settings.resource_processor_service.as_deref())?
            .with_source_preflight_routes(&runtime, &settings.resolved_source_preflight_routes())
            .with_frame_trace(frame_trace)
            .with_required_frame_leases(settings.require_frame_lease)
            .with_gpu_processor_opt_in(settings.gpu_processor_opt_in)
            .with_processing_frame_settings(settings.processing_frame_settings.clone());
            let unavailable_extensions = plane.unavailable_extensions().clone();
            for service in &unavailable_extensions {
                let _ = runtime.log(
                    amaterasu_module_sdk::LogLevel::Warning,
                    "video.encoder",
                    &format!(
                        "extension encoder unavailable service={service} fallback=standard_codecs"
                    ),
                );
            }
            (Box::new(plane), unavailable_extensions)
        } else {
            (Box::new(Disabled), Default::default())
        };
        let mut random = [0u8; 8];
        getrandom::fill(&mut random).map_err(|_| "video entropy unavailable")?;
        let unit_service = settings.unit_service.clone();
        let encoder_catalog = encoder_catalog::Catalog::new(&settings, &random);
        let mut pipeline = Pipeline::new(
            settings,
            format!("{:016x}", u64::from_le_bytes(random)),
            queues.clone(),
        );
        pipeline.set_unavailable_extensions(unavailable_extensions);
        pipeline.enable_stream_issue_reports();
        let unit_factory = unit_service
            .as_ref()
            .map(|_| native::unit::Factory::new(queues.clone()));
        let factory = native::Factory::new(queues);
        runtime.require_success(Command::Register {
            service: service.clone(),
        })?;
        // SAFETY: factory is boxed before registration and retained through module
        // lifetime. Signed dependency order stops consumers before destroying video.
        unsafe { amaterasu_module_sdk::video::register(&runtime, &service, &factory.api) }?;
        if let (Some(service), Some(factory)) = (unit_service, &unit_factory) {
            // SAFETY: the optional factory is boxed and retained until module unload.
            unsafe {
                amaterasu_module_sdk::video_framing::register_video(
                    &runtime,
                    &service,
                    &factory.api,
                )
            }?;
        }
        Ok(Self {
            runtime,
            pipeline,
            plane,
            _factory: factory,
            source_preflight,
            _unit_factory: unit_factory,
            encoder_catalog,
        })
    }

    fn prepare_shutdown(&mut self, remaining_ms: u64) -> ModuleResult<()> {
        self.pipeline.prepare_shutdown(remaining_ms);
        self.encoder_catalog.close_admission();
        Ok(())
    }

    fn quiesce(&mut self) -> ModuleResult<bool> {
        let runtime = &self.runtime;
        let catalog_idle = self.encoder_catalog.quiesce(runtime);
        self.pipeline
            .quiesce(&mut *self.plane, &mut |command| {
                send_pipeline_command(runtime, command)
            })
            .map(|pipeline_idle| catalog_idle && pipeline_idle)
    }

    fn tick(&mut self) -> ModuleResult<()> {
        let _priority = amaterasu_module_sdk::threading::ScopedThreadPriority::best_effort(
            amaterasu_module_sdk::threading::ThreadPriority::High,
        );
        let runtime = &self.runtime;
        self.pipeline.tick(&mut *self.plane, &mut |command| {
            send_pipeline_command(runtime, command)
        });
        self.encoder_catalog
            .tick(runtime, self.pipeline.has_streams());
        match runtime.send(Command::Poll {})? {
            Response::Pending => Ok(()),
            Response::Request {
                id,
                caller,
                payload,
                ..
            } => {
                if !matches!(
                    runtime.send(Command::CheckRequest { request: id })?,
                    Response::Ok
                ) {
                    return Ok(());
                }
                let mut send = |command| send_pipeline_command(runtime, command);
                if !self.source_preflight.operation_allowed(&caller, &payload) {
                    rpc::complete(&mut send, id, error("source_preflight_only"));
                    return Ok(());
                }
                if payload["action"]
                    == amaterasu_module_sdk::encode::SELECTED_ENCODER_CATALOG_ACTION
                {
                    let response = if payload.as_object().is_some_and(|object| object.len() == 1) {
                        self.encoder_catalog.read()
                    } else {
                        error("invalid_request")
                    };
                    rpc::complete(&mut send, id, response);
                    return Ok(());
                }
                if payload["action"] == "preflight_source" {
                    if self.pipeline.admission_closed() {
                        rpc::complete(&mut send, id, error("shutting_down"));
                        return Ok(());
                    }
                    let response =
                        self.source_preflight
                            .handle(runtime, self.plane.as_mut(), id, payload);
                    rpc::complete(&mut send, id, response);
                    return Ok(());
                }
                match serde_json::from_value::<Operation>(payload) {
                    Ok(operation) => self.pipeline.handle(&caller, id, operation, &mut send),
                    Err(_) => {
                        rpc::complete(&mut send, id, error("invalid_request"));
                    }
                }
                Ok(())
            }
            _ => Err("video request polling failed".into()),
        }
    }
}

fn configure_processing(
    settings: &mut Settings,
    composition: &amaterasu_module_sdk::processing_composition::ProcessingComposition,
) -> ModuleResult<String> {
    use amaterasu_module_sdk::{media::native_contracts, processing_composition as sdk};
    let consumer = composition
        .frame_consumer
        .as_ref()
        .ok_or("video processing composition has no selected consumer")?;
    let service = sdk::require_contract(consumer, amaterasu_module_sdk::video::CONTRACT, 1, 0)?;
    let processor = composition
        .processor
        .as_ref()
        .ok_or("video processing composition has no selected processor")?;
    let processor_service =
        sdk::require_contract(processor, native_contracts::FRAME_PROCESSOR, 1, 0)?;
    if settings.cpu_processor_service.is_some() || settings.resource_processor_service.is_some() {
        return Err("video already selects a different processor".into());
    }
    settings.gpu_processor_service = Some(processor_service.to_owned());
    settings.gpu_processor_opt_in = composition.lifecycle.is_some();
    settings.processing_frame_settings = match (&composition.lifecycle, &composition.frame_settings)
    {
        (None, Some(settings)) if settings.is_object() => Some(settings.clone()),
        (Some(_), None) => None,
        _ => {
            return Err(
                "selected frame processor requires explicit frame settings or lifecycle".into(),
            );
        }
    };
    settings.processing_lifecycle_service = composition
        .lifecycle
        .as_ref()
        .map(|lifecycle| {
            sdk::require_contract(
                lifecycle,
                amaterasu_module_sdk::extension_api::SESSION_LIFECYCLE_SERVICE,
                1,
                0,
            )
            .map(str::to_owned)
        })
        .transpose()?;
    Ok(service.to_owned())
}

impl Drop for Video {
    fn drop(&mut self) {
        let runtime = &self.runtime;
        let _ = self.encoder_catalog.quiesce(runtime);
        self.pipeline.stop_native(&mut *self.plane);
        self.pipeline
            .shutdown(&mut |command| send_pipeline_command(runtime, command));
    }
}

// Pipeline state machines retain each observed result before separately
// releasing its broker record. The ephemeral helper releases internally and
// can hide that result when the release acknowledgement is lost.
fn send_pipeline_command(runtime: &RuntimeClient, command: Command) -> ModuleResult<Response> {
    runtime.send(command)
}

#[cfg(all(not(feature = "test-support"), not(feature = "submitted-extensions")))]
amaterasu_module_sdk::export_module!(Video);
// Native factories own independent queue state. Capture/encoder bindings are created
// and retired on this worker; no borrowed native state moves between threads.
#[cfg(all(not(feature = "test-support"), feature = "submitted-extensions"))]
amaterasu_module_sdk::export_module!(amaterasu_module_sdk::service_worker::ServiceWorker<Video>);

#[cfg(test)]
mod lifecycle_tests;

#[cfg(test)]
mod migrated_policy_tests {
    use super::*;

    fn migrated_policy() -> serde_json::Value {
        let path = std::env::var("AMATERASU_MIGRATED_REPORT").unwrap();
        let report: serde_json::Value =
            serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        report["optional_bootstrap"]["policy"].clone()
    }

    #[test]
    #[ignore = "needs AMATERASU_MIGRATED_REPORT from the release review"]
    fn reviewed_installed_policy_starts_video() {
        let policy = migrated_policy();
        let id = "amaterasu.linux-session-video";
        let mut settings: Settings =
            serde_json::from_value(policy["settings"][id].clone()).unwrap();
        let composition =
            serde_json::from_value(policy["processing_compositions"][id].clone()).unwrap();
        configure_processing(&mut settings, &composition).unwrap();
        settings.validate().unwrap();
        assert!(settings.require_frame_lease);
        assert_eq!(
            settings.gpu_processor_service.as_deref(),
            Some("amaterasu.rtx-hdr/1")
        );
    }
}
