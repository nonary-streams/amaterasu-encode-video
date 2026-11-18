//! Trace sink for a native pump whose encoder returns output synchronously.
use super::*;
use amaterasu_module_sdk::trace::{Tracer, names};
use std::sync::Mutex;

const NAMES: [&str; 4] = [
    names::VIDEO_TRACK,
    names::VIDEO_CAPTURE_STARTED,
    names::VIDEO_ENCODER_SUBMITTED,
    names::VIDEO_PACKET_QUEUED,
];

pub(super) type Records = Mutex<Vec<(u64, &'static str)>>;

/// # Safety
/// The recorder must outlive every copy of the returned tracer.
pub(super) unsafe fn tracer(records: &Records) -> crate::frame_trace::FrameTrace {
    unsafe extern "C" fn now(_: *mut c_void) -> u64 {
        1
    }
    unsafe extern "C" fn intern(_: *mut c_void, name: BorrowedBytes, out: *mut u16) -> Status {
        // SAFETY: the SDK lends the name and the output slot for this call.
        let name = unsafe { name.read() }.unwrap();
        let Some(index) = NAMES.iter().position(|known| known.as_bytes() == name) else {
            return STATUS_INVALID_ARGUMENT;
        };
        unsafe { *out = index as u16 + 1 };
        STATUS_OK
    }
    unsafe extern "C" fn record(
        context: *mut c_void,
        items: *const TraceRecord,
        len: usize,
    ) -> Status {
        // SAFETY: the caller keeps the recorder live and lends this record slice.
        let sink = unsafe { &*context.cast::<Records>() };
        let items = unsafe { std::slice::from_raw_parts(items, len) };
        let mut records = sink.lock().unwrap();
        for item in items {
            records.push((item.flow, NAMES[usize::from(item.stage) - 1]));
        }
        STATUS_OK
    }
    let table = TraceSinkApi {
        header: AbiHeader::of::<TraceSinkApi>(),
        context: std::ptr::from_ref(records).cast_mut().cast(),
        now,
        intern,
        record,
    };
    // SAFETY: from_address copies the table. Its context outlives the traced
    // plane and packet queue in this fixture.
    let sink = unsafe { TraceSink::from_address(std::ptr::from_ref(&table) as usize) }.unwrap();
    crate::frame_trace::FrameTrace::new(Tracer::with_sink(sink))
}

pub(super) unsafe extern "C" fn immediate_packet(
    context: *mut c_void,
    _: u64,
    sink: PacketSink,
) -> Status {
    // SAFETY: the test owns the encoder context for this synchronous call.
    let harness = unsafe { &*context.cast::<Harness>() };
    if harness.encoder_polls.replace(1) != 0 {
        return MEDIA_PENDING;
    }
    let frame = harness.submitted.borrow();
    let Some(frame) = frame.last() else {
        return MEDIA_PENDING;
    };
    let bytes = [42];
    let packet = EncodedPacket {
        data: bytes.as_ptr(),
        len: bytes.len(),
        codec: CODEC_H264,
        flags: FLAG_END_OF_ACCESS_UNIT,
        timestamp_us: frame.timestamp_us,
        sequence: frame.sequence,
    };
    // SAFETY: the packet and bytes remain live through the sink call.
    unsafe { sink.send(&packet) }
}
