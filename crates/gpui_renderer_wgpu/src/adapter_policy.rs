//! The app can steer the windows to a GPU adapter and keep them off adapters whose
//! driver crashes the process.
//!
//! A driver can crash the process in the try of an adapter: in the surface test or in
//! the device request. No error comes back, so the renderer cannot skip the adapter on
//! its own. The policy sees each adapter before its try. The app can write down the
//! adapter before the try, find the record at its next start, and refuse the adapter.

use std::sync::OnceLock;

/// Decides the order of the adapters that the windows try, and which ones they try.
pub trait AdapterPolicy: Send + Sync + 'static {
    /// Tells whether a window may try the adapter. The renderer calls it right before
    /// the try, in the order of the adapters. `named` is true when `WGPU_ADAPTER_NAME`
    /// names the adapter.
    fn admit(&self, info: &wgpu::AdapterInfo, named: bool) -> bool;

    /// The try of an admitted adapter failed with an error. The process lives on.
    fn failed(&self, info: &wgpu::AdapterInfo);

    /// Tells whether the app prefers the adapter. A preferred adapter goes before the
    /// others, after the adapters that `WGPU_ADAPTER_NAME` or `ZED_DEVICE_ID` pick.
    /// A preference changes only the order: `admit` still decides.
    fn prefers(&self, _info: &wgpu::AdapterInfo) -> bool {
        false
    }

    /// The adapters of an instance of a window, in the order of their tries. The
    /// renderer calls it each time it lists them, before the tries.
    fn listed(&self, _adapters: &[wgpu::AdapterInfo]) {}
}

static POLICY: OnceLock<Box<dyn AdapterPolicy>> = OnceLock::new();

/// Sets the policy of the process. Call it before the first window opens. A second
/// call fails and gives the policy back.
pub fn set_adapter_policy(policy: Box<dyn AdapterPolicy>) -> Result<(), Box<dyn AdapterPolicy>> {
    POLICY.set(policy)
}

/// The policy of the process, if the app set one.
pub(crate) fn adapter_policy() -> Option<&'static dyn AdapterPolicy> {
    POLICY.get().map(|policy| &**policy)
}
