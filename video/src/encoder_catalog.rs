//! Idle enumeration of the same control service used by a regular Video Open.
use crate::model::{Settings, error};
use crate::plane::ENCODE;
use amaterasu_module_sdk::{Command, Response, RuntimeClient};
use serde_json::{Value, json};
use std::time::{Duration, Instant};

const REFRESH: Duration = Duration::from_secs(300);
const RETRY: Duration = Duration::from_secs(5);
const TIMEOUT_MS: u64 = 10_000;

struct Pending {
    operation: String,
    child: Option<u64>,
    result: Option<Value>,
    started: Instant,
}

pub(crate) struct Catalog {
    enabled: bool,
    requested: bool,
    service: String,
    epoch: u64,
    sequence: u64,
    pending: Option<Pending>,
    snapshot: Option<Value>,
    next: Instant,
}

impl Catalog {
    pub fn new(settings: &Settings, epoch: &[u8; 8]) -> Self {
        Self {
            enabled: settings.enabled && !settings.resolved_providers().is_empty(),
            requested: false,
            service: settings.encoder_provider.clone(),
            epoch: u64::from_le_bytes(*epoch),
            sequence: 0,
            pending: None,
            snapshot: None,
            next: Instant::now(),
        }
    }

    pub fn close_admission(&mut self) {
        self.enabled = false;
    }

    pub fn quiesce(&mut self, runtime: &RuntimeClient) -> bool {
        self.close_admission();
        self.tick(runtime, false);
        self.pending.is_none()
    }

    pub fn read(&mut self) -> Value {
        if !self.enabled {
            return json!({"ok":true,"enabled":false,"encoders":[]});
        }
        self.requested = true;
        self.snapshot
            .clone()
            .unwrap_or_else(|| error("encoder_catalog_pending"))
    }

    pub fn tick(&mut self, runtime: &RuntimeClient, active: bool) {
        if self.pending.is_none() {
            if !self.enabled || !self.requested || active || Instant::now() < self.next {
                return;
            }
            self.sequence = self.sequence.wrapping_add(1);
            self.pending = Some(Pending {
                operation: format!("video-catalog-{:016x}-{}", self.epoch, self.sequence),
                child: None,
                result: None,
                started: Instant::now(),
            });
        }
        let pending = self.pending.as_mut().expect("pending catalog read");
        let expired = pending.started.elapsed() >= Duration::from_millis(TIMEOUT_MS);
        let cancelling = !self.enabled || expired;
        if pending.child.is_none() {
            // Lookup an uncertain submission without creating an encoder probe
            // once another stream has started or this observation has expired.
            let payload = json!({"action":"enumerate"});
            let command = if active || cancelling {
                Command::LookupRequest {
                    service: self.service.clone(),
                    payload,
                    operation_id: pending.operation.clone(),
                    parent: None,
                }
            } else {
                Command::Request {
                    service: self.service.clone(),
                    payload,
                    operation_id: pending.operation.clone(),
                    timeout_ms: TIMEOUT_MS,
                    parent: None,
                }
            };
            match runtime.send(command) {
                Ok(Response::Accepted { id }) => pending.child = Some(id),
                Ok(Response::Error { .. }) => {
                    self.pending = None;
                    self.next = Instant::now() + RETRY;
                    return;
                }
                _ => return,
            }
        }
        let child = pending.child.expect("admitted catalog read");
        if cancelling {
            if crate::rpc::cancel(&mut |command| runtime.send(command), child) {
                self.pending = None;
                self.next = Instant::now() + RETRY;
            }
            return;
        }
        if pending.result.is_none() {
            match runtime.send(Command::TakeResult { request: child }) {
                Ok(Response::Result { payload }) => pending.result = Some(payload),
                Ok(Response::Error { code, .. }) if code == "not_found" => {
                    self.pending = None;
                    self.next = Instant::now() + RETRY;
                    return;
                }
                _ => return,
            }
        }
        match runtime.send(Command::ReleaseResult { request: child }) {
            Ok(Response::Ok) => {}
            Ok(Response::Error { code, .. }) if code == "not_found" => {}
            _ => return,
        }
        let pending = self.pending.take().expect("settled catalog read");
        let mut reply = pending.result.expect("catalog result observed");
        if self.service == ENCODE
            && let Some(entries) = reply.get_mut("encoders").and_then(Value::as_array_mut)
        {
            for entry in entries.iter_mut().filter(|entry| legacy_cuda_sdr10(entry)) {
                entry["sdr10"] = json!(true);
            }
        }
        if reply["ok"] == true && (reply["enabled"] == false || reply["encoders"].is_array()) {
            self.snapshot = Some(reply);
            self.next = Instant::now() + REFRESH;
        } else {
            self.next = Instant::now() + RETRY;
        }
    }
}

/// The stock CUDA provider's earlier hdr10 field came from the native
/// ten-bit input/encode check shared by its SDR and HDR implementations.
pub(crate) fn legacy_cuda_sdr10(entry: &Value) -> bool {
    entry.get("sdr10").is_none()
        && entry["hdr10"] == true
        && matches!(
            (entry["codec"].as_str(), entry["identity"]["clsid"].as_str()),
            (Some("hevc"), Some("amaterasu.hardware.nvenc-cuda.hevc"))
                | (Some("av1"), Some("amaterasu.hardware.nvenc-cuda.av1"))
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use amaterasu_module_sdk::abi::{self, AbiHeader, BorrowedBytes, HostApi, ReplySink};
    use std::{ffi::c_void, sync::Mutex};

    #[test]
    fn only_legacy_stock_ten_bit_evidence_can_supply_missing_sdr_field() {
        let mut entry = json!({
            "codec": "hevc",
            "identity": {"clsid": "amaterasu.hardware.nvenc-cuda.hevc"},
            "hdr10": true
        });
        assert!(legacy_cuda_sdr10(&entry));
        entry["sdr10"] = json!(false);
        assert!(!legacy_cuda_sdr10(&entry));
        entry.as_object_mut().unwrap().remove("sdr10");
        entry["identity"]["clsid"] = json!("replacement.hevc");
        assert!(!legacy_cuda_sdr10(&entry));
    }

    #[test]
    fn selected_encoder_supplies_catalog_and_retains_it_until_result_release() {
        let settings = Settings {
            enabled: true,
            encoder_provider: "vendor.encoder/1".into(),
            ..Settings::default()
        };
        let mut catalog = Catalog::new(&settings, &[0; 8]);
        let state = Mutex::new(Vec::<Command>::new());
        let endpoint = HostApi {
            header: AbiHeader::of::<HostApi>(),
            context: (&raw const state).cast_mut().cast(),
            invoke,
        };
        // SAFETY: the mutex is alive for the entire endpoint lifetime.
        let runtime = unsafe { RuntimeClient::from_endpoint(endpoint) };

        catalog.tick(&runtime, false);
        assert!(state.lock().unwrap().is_empty());
        assert_eq!(catalog.read(), error("encoder_catalog_pending"));
        catalog.tick(&runtime, true);
        assert!(state.lock().unwrap().is_empty());

        catalog.tick(&runtime, false);
        assert_eq!(catalog.read(), error("encoder_catalog_pending"));
        catalog.tick(&runtime, false);
        assert_eq!(catalog.read()["encoders"][0]["mode_limit"]["fps"], 120);
        assert_eq!(state.lock().unwrap().len(), 4);
    }

    unsafe extern "C" fn invoke(
        context: *mut c_void,
        input: BorrowedBytes,
        reply: ReplySink,
    ) -> abi::Status {
        // SAFETY: caller retains a live mutex, and the runtime retains request bytes through this call.
        let state = unsafe { &*context.cast::<Mutex<Vec<Command>>>() };
        let command: Command = serde_json::from_slice(unsafe { input.read().unwrap() }).unwrap();
        let mut commands = state.lock().unwrap();
        let response = match &command {
            Command::Request {
                service,
                payload,
                parent,
                ..
            } => {
                assert_eq!(service, "vendor.encoder/1");
                assert_eq!(payload, &json!({"action":"enumerate"}));
                assert!(parent.is_none());
                Response::Accepted { id: 8 }
            }
            Command::TakeResult { request: 8 } => Response::Result {
                payload: json!({"ok":true,"enabled":true,"encoders":[
                    {"codec":"h264","hardware":false,"mode_limit":{"width":3840,"height":2160,"fps":120}}
                ]}),
            },
            Command::ReleaseResult { request: 8 } if commands.len() == 2 => Response::Pending,
            Command::ReleaseResult { request: 8 } => Response::Ok,
            _ => panic!("unexpected command: {command:?}"),
        };
        commands.push(command);
        // SAFETY: the sink copies the serialized response synchronously.
        unsafe {
            reply.send(&serde_json::to_vec(&response).unwrap());
        }
        abi::STATUS_OK
    }
}
