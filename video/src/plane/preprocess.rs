//! Forward one outstanding CPU frame per stream to the selected fit provider.
use super::{Progress, Pump, Submission, elapsed_micros, submit_to_encoder};
use amaterasu_media::{
    CaptureApiPrefix, ColorMode, CpuFrame, CpuFrameFitApi, CpuFrameFitTarget, EncoderApi,
    FrameSink, MEDIA_BUSY, MEDIA_PENDING, MEDIA_UNSUPPORTED,
};
use amaterasu_module_sdk::{
    NativeBinding, RuntimeClient,
    abi::{STATUS_INVALID_ARGUMENT, STATUS_OK, Status},
    trace::TraceTime,
};
use std::{collections::BTreeMap, ffi::c_void, time::Instant};

pub(super) const UNAVAILABLE: &str = "cpu_frame_fit_provider_unavailable";

pub(super) struct Processor {
    binding: NativeBinding,
    pending: BTreeMap<u64, Pending>,
}

struct Pending {
    encoder: u64,
    capture: u64,
    timestamp_us: u64,
    sequence: u64,
    trace_started: Option<TraceTime>,
}

impl Processor {
    pub(super) fn bind(
        runtime: &RuntimeClient,
        service: &str,
    ) -> amaterasu_module_sdk::ModuleResult<Self> {
        Ok(Self {
            binding: amaterasu_module_sdk::media::cpu_fit::bind(runtime, service)?,
            pending: BTreeMap::new(),
        })
    }

    pub(super) fn pump(
        &mut self,
        capture: &CaptureApiPrefix,
        encoder: &EncoderApi,
        input: &Pump<'_>,
        trace_started: Option<TraceTime>,
    ) -> Result<Progress, &'static str> {
        if self.pending.get(&input.video).is_some_and(|pending| {
            pending.encoder != input.encoder || pending.capture != input.capture
        }) {
            self.remove(input.video);
        }
        // SAFETY: the SDK binding authenticates the native family and version.
        let api = unsafe { self.binding.table::<CpuFrameFitApi>() }
            .map_err(|_| "cpu_frame_fit_interface")?;
        let mut progress = Progress::default();
        if let Some(pending) = self.pending.get(&input.video) {
            let mut output = Output {
                pending,
                submission: encoder_submission(encoder, input),
                invalid: false,
            };
            let sink = FrameSink {
                context: (&mut output as *mut Output<'_>).cast(),
                write: receive_frame,
            };
            // SAFETY: the sink's stack context stays live through this call.
            let status = unsafe { (api.receive)(api.base.context, input.video, sink) };
            if !output.submission.called
                && !matches!(status, STATUS_OK | MEDIA_BUSY | MEDIA_PENDING)
            {
                return Err(UNAVAILABLE);
            }
            if output.invalid
                || (output.submission.called && status != output.submission.status)
                || (!output.submission.called && status == STATUS_OK)
                || !matches!(status, STATUS_OK | MEDIA_BUSY | MEDIA_PENDING)
            {
                return Err("cpu_frame_fit_output_failed");
            }
            progress.dropped = output.submission.called && status == MEDIA_BUSY;
            progress.encoder_submit_us = output.submission.encoder_submit_us;
            progress.frame_copy_us = output.submission.frame_copy_us;
            if status == STATUS_OK {
                progress.submitted = true;
                progress.frame = output.submission.frame;
                progress.owned_frame = output.submission.owned_frame;
                progress.capture_trace_started = pending.trace_started;
                self.pending.remove(&input.video);
            }
        }
        progress.capture_deferred =
            input.capture_due && (progress.submitted || self.pending.contains_key(&input.video));
        if input.capture_due && !progress.capture_deferred {
            let color_mode = input.configuration.color_mode;
            let mut source = Source {
                api,
                video: input.video,
                target: CpuFrameFitTarget {
                    width: input.configuration.width,
                    height: input.configuration.height,
                    bt709: u32::from(matches!(
                        color_mode,
                        ColorMode::Bt709Limited | ColorMode::Bt709Full
                    )),
                    full_range: u32::from(matches!(
                        color_mode,
                        ColorMode::Bt601Full | ColorMode::Bt709Full
                    )),
                },
                encoder: input.encoder,
                capture: input.capture,
                status: MEDIA_PENDING,
                accepted: None,
                trace_started,
                submission: encoder_submission(encoder, input),
            };
            let sink = FrameSink {
                context: (&mut source as *mut Source<'_>).cast(),
                write: submit_frame,
            };
            let started = Instant::now();
            // SAFETY: the capture callback borrows the stack sink only until return.
            let status = unsafe { (capture.read_frame)(capture.base.context, input.capture, sink) };
            progress.capture_callback_us = elapsed_micros(started);
            progress.capture_callback_count = 1;
            if let Some(pending) = source.accepted.take() {
                self.pending.insert(input.video, pending);
            }
            if !source.submission.called
                && !matches!(source.status, STATUS_OK | MEDIA_BUSY | MEDIA_PENDING)
            {
                return Err(UNAVAILABLE);
            }
            if !matches!(status, STATUS_OK | MEDIA_BUSY | MEDIA_PENDING) {
                self.remove(input.video);
                return Err("capture_failed");
            }
            if !matches!(source.status, STATUS_OK | MEDIA_BUSY | MEDIA_PENDING) {
                self.remove(input.video);
                return Err("cpu_frame_fit_submit_failed");
            }
            if self.pending.contains_key(&input.video) || source.submission.called {
                progress.capture_frame_count = 1;
            }
            if source.submission.called {
                progress.submitted = source.submission.status == STATUS_OK;
                progress.dropped = source.submission.status == MEDIA_BUSY;
                progress.frame = source.submission.frame;
                progress.owned_frame = source.submission.owned_frame;
                progress.encoder_submit_us = source.submission.encoder_submit_us;
                progress.frame_copy_us = source.submission.frame_copy_us;
            } else if !self.pending.contains_key(&input.video)
                && (matches!(status, MEDIA_BUSY | MEDIA_PENDING) || source.status == MEDIA_BUSY)
            {
                progress.capture_deferred = true;
            }
        }
        Ok(progress)
    }

    pub(super) fn remove(&mut self, stream: u64) {
        if self.pending.remove(&stream).is_some()
            && let Ok(api) = unsafe { self.binding.table::<CpuFrameFitApi>() }
        {
            // SAFETY: the binding remains live, and cancel never waits for its worker.
            unsafe { (api.cancel)(api.base.context, stream) };
        }
    }
}

fn encoder_submission<'a>(encoder: &'a EncoderApi, input: &Pump<'a>) -> Submission<'a> {
    Submission {
        api: encoder,
        processor: None,
        video: input.video,
        encoder: input.encoder,
        configuration: input.configuration,
        status: MEDIA_PENDING,
        called: false,
        frame_size_mismatch: false,
        track_wgc_arrival: false,
        capture_reused: false,
        capture_arrival: None,
        force_idr: input.force_idr,
        timestamp_us: input.timestamp_us,
        sequence: input.sequence,
        frame: None,
        owned_frame: None,
        encoder_submit_us: 0,
        frame_copy_us: 0,
    }
}

struct Source<'a> {
    api: &'a CpuFrameFitApi,
    video: u64,
    target: CpuFrameFitTarget,
    encoder: u64,
    capture: u64,
    status: Status,
    accepted: Option<Pending>,
    trace_started: Option<TraceTime>,
    submission: Submission<'a>,
}

unsafe extern "C" fn submit_frame(context: *mut c_void, frame: *const CpuFrame) -> Status {
    if context.is_null() || frame.is_null() {
        return STATUS_INVALID_ARGUMENT;
    }
    // SAFETY: the trusted capture provider retains the frame and sink for this call.
    let source = unsafe { &mut *context.cast::<Source<'_>>() };
    let frame = unsafe { &*frame };
    if source.status != MEDIA_PENDING || frame.validate().is_err() {
        source.status = STATUS_INVALID_ARGUMENT;
        return STATUS_INVALID_ARGUMENT;
    }
    // SAFETY: the selected processor sees the descriptor only during submit.
    source.status =
        unsafe { (source.api.submit)(source.api.base.context, source.video, frame, source.target) };
    if source.status == MEDIA_UNSUPPORTED {
        // The selected fit provider certified this frame as an identity transform.
        let mut frame = *frame;
        frame.timestamp_us = source.submission.timestamp_us;
        frame.sequence = source.submission.sequence;
        source.submission.called = true;
        // SAFETY: the original capture allocation remains live throughout submission.
        source.submission.status = unsafe { submit_to_encoder(&mut source.submission, &frame) };
        source.status = source.submission.status;
    } else if source.status == STATUS_OK {
        source.accepted = Some(Pending {
            encoder: source.encoder,
            capture: source.capture,
            timestamp_us: frame.timestamp_us,
            sequence: frame.sequence,
            trace_started: source.trace_started,
        });
    }
    source.status
}

struct Output<'a> {
    pending: &'a Pending,
    submission: Submission<'a>,
    invalid: bool,
}

unsafe extern "C" fn receive_frame(context: *mut c_void, frame: *const CpuFrame) -> Status {
    if context.is_null() || frame.is_null() {
        return STATUS_INVALID_ARGUMENT;
    }
    // SAFETY: the processor lends this descriptor through its synchronous callback.
    let output = unsafe { &mut *context.cast::<Output<'_>>() };
    let mut frame = unsafe { *frame };
    if output.submission.called
        || frame.timestamp_us != output.pending.timestamp_us
        || frame.sequence != output.pending.sequence
    {
        output.invalid = true;
        return STATUS_INVALID_ARGUMENT;
    }
    output.submission.called = true;
    frame.timestamp_us = output.submission.timestamp_us;
    frame.sequence = output.submission.sequence;
    // SAFETY: submission and copy finish before the provider reclaims the frame.
    output.submission.status = unsafe { submit_to_encoder(&mut output.submission, &frame) };
    output.submission.status
}
