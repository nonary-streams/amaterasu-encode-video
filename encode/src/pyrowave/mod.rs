//! Optional built-in implementation of the same encoder SDK used by external plugins.
mod color;
mod control;
mod framing;
#[cfg(feature = "pyrowave-gpu")]
mod gpu;
mod input;
mod library;
mod native;
mod session;
#[cfg(test)]
mod tests;

use amaterasu_module_sdk::{Command, ModuleResult, RuntimeClient};
use serde::Deserialize;
use serde_json::Value;
use std::path::PathBuf;

pub const FRAMING_SERVICE: &str = "amaterasu.encode.pyrowave-framing/1";
pub const CONTROL_SERVICE: &str = "amaterasu.encode.pyrowave/1";
pub const PROVIDER_SERVICE: &str = "amaterasu.encode.pyrowave-provider/1";
pub const CONSUMER_SERVICE: &str = "amaterasu.encode.pyrowave-consumer/1";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    pub library_path: PathBuf,
    #[serde(default = "gpu_default")]
    pub gpu_only: bool,
    #[serde(default)]
    pub transport_enabled: bool,
    /// The signed launch composition also includes both 4:4:4 profiles.
    #[serde(default)]
    pub transport_yuv444: bool,
}

impl Settings {
    fn transport_codec_modes(&self) -> Option<u32> {
        const PYROWAVE_YUV420: u32 = 0x0280_0000;
        const PYROWAVE_YUV444: u32 = 0x0500_0000;
        let full_chroma = if self.transport_yuv444 {
            PYROWAVE_YUV444
        } else {
            0
        };
        self.transport_enabled
            .then_some(PYROWAVE_YUV420 | full_chroma)
    }
}

fn gpu_default() -> bool {
    true
}

pub struct Plugin {
    shared: session::Shared,
    _registration: Box<native::Registration>,
    transport_codec_modes: Option<u32>,
    _framing: Box<amaterasu_module_sdk::video_framing::Factory<framing::Framer>>,
}
impl Plugin {
    pub fn register(runtime: &RuntimeClient, settings: Settings) -> ModuleResult<Self> {
        if !settings.library_path.is_absolute() {
            return Err("PyroWave requires a trusted absolute library path".into());
        }
        let transport_codec_modes = settings.transport_codec_modes();
        let selected = if settings.gpu_only {
            #[cfg(feature = "pyrowave-gpu")]
            {
                library::Runtime::load_gpu(&settings.library_path)?
            }
            #[cfg(not(feature = "pyrowave-gpu"))]
            {
                return Err("GPU-bound PyroWave requires the pyrowave-gpu build feature".into());
            }
        } else {
            library::Runtime::load(&settings.library_path)?
        };
        let shared = session::State::new(selected);
        let registration = Box::new(native::Registration::new(shared.clone()));
        for service in [CONTROL_SERVICE, PROVIDER_SERVICE, CONSUMER_SERVICE] {
            runtime.require_success(Command::Register {
                service: service.into(),
            })?;
        }
        // SAFETY: the module owns these stable factory contexts until consumers
        // retire. SDK adapters retain the authenticated binding principal.
        unsafe {
            runtime.register_native_typed(
                PROVIDER_SERVICE,
                amaterasu_module_sdk::media::native_contracts::ENCODER_PROVIDER,
                &registration.provider,
            )?;
            runtime.register_native_typed(
                CONSUMER_SERVICE,
                amaterasu_module_sdk::media::native_contracts::FRAME_RESOURCE_CONSUMER,
                &registration.consumer,
            )?;
        }
        let framing = amaterasu_module_sdk::video_framing::Factory::new(framing::Framer);
        runtime.require_success(Command::Register {
            service: FRAMING_SERVICE.into(),
        })?;
        // SAFETY: the boxed factory is retained for the complete plugin lifetime.
        unsafe {
            amaterasu_module_sdk::video_framing::register(runtime, FRAMING_SERVICE, &framing)
        }?;
        Ok(Self {
            transport_codec_modes,
            _framing: framing,
            shared,
            _registration: registration,
        })
    }
    pub fn transport_codec_modes(&self) -> Option<u32> {
        self.transport_codec_modes
    }
    pub fn control(
        &self,
        owner: &str,
        payload: Value,
    ) -> Result<(Value, Option<u64>), &'static str> {
        self.shared
            .try_lock()
            .map_err(|_| "encoder_busy")?
            .control(owner, payload)
    }
    pub fn close(&self, owner: &str, id: u64) {
        self.shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .close(owner, id);
    }
}
