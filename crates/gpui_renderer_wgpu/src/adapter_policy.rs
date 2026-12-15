//! The app can steer the windows to a GPU adapter, keep them off adapters whose
//! driver crashes the process, and set the options of the backends.
//!
//! A driver can crash the process in the try of an adapter: in the surface test or in
//! the device request. No error comes back, so the renderer cannot skip the adapter on
//! its own. The policy sees each adapter before its try. The app can write down the
//! adapter before the try, find the record at its next start, and refuse the adapter.

use std::sync::OnceLock;

/// Decides the order of the adapters that the windows try, which ones they try, and
/// the options of the backends.
pub trait AdapterPolicy: Send + Sync + 'static {
    /// Tells whether a window may try the adapter. The renderer calls it right before
    /// the try, in the order of the adapters. `named` is true when `WGPU_ADAPTER_NAME`
    /// names the adapter.
    fn admit(&self, _info: &wgpu::AdapterInfo, _named: bool) -> bool {
        true
    }

    /// The try of an admitted adapter failed with an error. The process lives on.
    fn failed(&self, _info: &wgpu::AdapterInfo) {}

    /// The name of the adapter that the app prefers. A GPU with this name goes before
    /// the others, after the adapters that `WGPU_ADAPTER_NAME` or `GPUI_DEVICE_ID`
    /// pick. A preference changes only the order: `admit` still decides.
    fn preferred_adapter(&self) -> Option<&str> {
        None
    }

    /// The adapters of an instance of a window, in the order of their tries. The
    /// renderer calls it each time it lists them, before the tries.
    fn listed(&self, _adapters: &[wgpu::AdapterInfo]) {}

    /// The backend options of each instance of the windows and of the headless
    /// renderer, such as the shader compiler of DX12. The renderer calls it each time
    /// it makes an instance.
    fn backend_options(&self) -> wgpu::BackendOptions {
        wgpu::BackendOptions::from_env_or_default()
    }
}

/// The policy of a process whose app sets none.
pub(crate) struct DefaultPolicy;

impl AdapterPolicy for DefaultPolicy {}

static POLICY: OnceLock<Box<dyn AdapterPolicy>> = OnceLock::new();

/// Sets the policy of the process. Call it before the first window opens. A second
/// call fails and gives the policy back.
pub fn set_adapter_policy(policy: Box<dyn AdapterPolicy>) -> Result<(), Box<dyn AdapterPolicy>> {
    POLICY.set(policy)
}

/// The policy of the process: the one of the app, else the default one.
pub(crate) fn adapter_policy() -> &'static dyn AdapterPolicy {
    POLICY.get().map_or(&DefaultPolicy, |policy| &**policy)
}
