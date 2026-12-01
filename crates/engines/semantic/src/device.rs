//! Where the models run: the CPU, or a GPU when the build has one and the machine has one. A GPU needs a build with the
//! `cuda` (NVIDIA) or `metal` (Apple) feature; the default build is CPU only and portable. `auto` takes the GPU if there is
//! one and falls back to the CPU; a GPU named explicitly that cannot be used is an error, because the choice is the user's.

pub use candle_core::Device;
use candle_core::DeviceLocation;
use std::sync::OnceLock;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DevicePref {
    Auto,
    Cpu,
    Cuda,
    Metal,
}

impl std::str::FromStr for DevicePref {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" | "" => Ok(DevicePref::Auto),
            "cpu" => Ok(DevicePref::Cpu),
            "cuda" | "gpu" => Ok(DevicePref::Cuda),
            "metal" => Ok(DevicePref::Metal),
            other => Err(format!(
                "unknown device {other:?}: use auto, cpu, cuda or metal"
            )),
        }
    }
}

fn cuda() -> Result<Device, String> {
    #[cfg(feature = "cuda")]
    {
        Device::new_cuda(0).map_err(|e| format!("no usable NVIDIA GPU (device 0): {e}"))
    }
    #[cfg(not(feature = "cuda"))]
    {
        Err(
            "this build has no CUDA support: build with `--features cuda` (needs the CUDA toolkit)"
                .into(),
        )
    }
}

fn metal() -> Result<Device, String> {
    #[cfg(feature = "metal")]
    {
        Device::new_metal(0).map_err(|e| format!("no usable Apple GPU: {e}"))
    }
    #[cfg(not(feature = "metal"))]
    {
        Err("this build has no Metal support: build with `--features metal` (macOS)".into())
    }
}

/// The device a preference asks for. `Auto` tries CUDA, then Metal, then the CPU, and never fails.
pub fn select(pref: DevicePref) -> Result<Device, String> {
    match pref {
        DevicePref::Cpu => Ok(Device::Cpu),
        DevicePref::Cuda => cuda(),
        DevicePref::Metal => metal(),
        DevicePref::Auto => Ok(cuda().or_else(|_| metal()).unwrap_or(Device::Cpu)),
    }
}

/// `cpu`, `cuda:0` (the card's index) or `metal`.
pub fn name(device: &Device) -> String {
    match device.location() {
        DeviceLocation::Cpu => "cpu".into(),
        DeviceLocation::Cuda { gpu_id } => format!("cuda:{gpu_id}"),
        // a Metal id is the system's registry id, not an ordinal worth showing
        DeviceLocation::Metal { .. } => "metal".into(),
    }
}

/// One model at a time on a GPU. Models share the one device from several threads (a background embedder, request-path
/// tagging and reranking), and candle's Metal backend gave wrong answers when they overlapped (measured: the entity tagger
/// returned a whole sentence as one entity). Lock order is not uniform: the embedder takes its own model lock and then this
/// one, the reranker and the tagger take this one and then their model lock. That cannot cycle only because each model's lock
/// is used by that model alone: never take another model's lock while holding this one.
static GPU: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// The guard a model holds while it runs on `device`; the CPU needs none. Waits for the GPU.
pub fn exclusive(device: &Device) -> Option<std::sync::MutexGuard<'static, ()>> {
    // a poisoned lock guards nothing a panic could have left half-done: the GPU call either finished or did not
    (!device.is_cpu()).then(|| GPU.lock().unwrap_or_else(|e| e.into_inner()))
}

/// The GPU is in use by another model.
#[derive(Debug, PartialEq, Eq)]
pub struct GpuBusy;

/// Like `exclusive`, but `Err(GpuBusy)` when the GPU is in use, for callers that must not wait.
pub fn try_exclusive(
    device: &Device,
) -> Result<Option<std::sync::MutexGuard<'static, ()>>, GpuBusy> {
    if device.is_cpu() {
        return Ok(None);
    }
    match GPU.try_lock() {
        Ok(g) => Ok(Some(g)),
        Err(std::sync::TryLockError::Poisoned(e)) => Ok(Some(e.into_inner())),
        Err(std::sync::TryLockError::WouldBlock) => Err(GpuBusy),
    }
}

static CURRENT: OnceLock<Device> = OnceLock::new();

/// The device every model loads on from now on, set once at start; false if it was already set.
pub fn set_current(device: Device) -> bool {
    CURRENT.set(device).is_ok()
}

/// The configured device, or the CPU if none was set (tests, tools that never set one).
pub fn current() -> Device {
    CURRENT.get().cloned().unwrap_or(Device::Cpu)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_preference_is_read_case_insensitively_and_an_unknown_one_is_refused() {
        assert_eq!("auto".parse(), Ok(DevicePref::Auto));
        assert_eq!("".parse(), Ok(DevicePref::Auto));
        assert_eq!(" CPU ".parse(), Ok(DevicePref::Cpu));
        assert_eq!("CUDA".parse(), Ok(DevicePref::Cuda));
        assert_eq!("gpu".parse(), Ok(DevicePref::Cuda));
        assert_eq!("metal".parse(), Ok(DevicePref::Metal));
        assert!("tpu"
            .parse::<DevicePref>()
            .unwrap_err()
            .contains("auto, cpu, cuda or metal"));
    }

    #[test]
    fn the_cpu_is_always_available_and_named() {
        assert_eq!(name(&select(DevicePref::Cpu).unwrap()), "cpu");
        assert_eq!(name(&current()), "cpu", "nothing set: the CPU");
    }

    #[test]
    fn auto_never_fails_and_a_gpu_the_build_lacks_is_an_error_that_says_how_to_build_it() {
        assert!(select(DevicePref::Auto).is_ok());
        #[cfg(not(feature = "cuda"))]
        assert!(select(DevicePref::Cuda)
            .unwrap_err()
            .contains("--features cuda"));
        #[cfg(not(feature = "metal"))]
        assert!(select(DevicePref::Metal)
            .unwrap_err()
            .contains("--features metal"));
        #[cfg(not(any(feature = "cuda", feature = "metal")))]
        assert_eq!(name(&select(DevicePref::Auto).unwrap()), "cpu");
    }

    #[test]
    fn the_cpu_needs_no_lock_and_a_gpu_lock_is_exclusive_and_try_never_waits() {
        // the CPU: no guard, never busy
        assert!(exclusive(&Device::Cpu).is_none());
        assert_eq!(try_exclusive(&Device::Cpu).map(|g| g.is_none()), Ok(true));
        // the lock itself (a GPU device cannot be built here, so the static is exercised directly)
        let held = GPU.lock().unwrap();
        assert!(GPU.try_lock().is_err(), "a second taker finds it held");
        drop(held);
        assert!(GPU.try_lock().is_ok(), "and gets it once it is released");
    }
}
