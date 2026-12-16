//! Which adapters a window tries, and in which order.

use crate::adapter_policy::{AdapterPolicy, adapter_policy};
use crate::wgpu_context::{CompositorGpuHint, ContextError};
use anyhow::Context as _;
use gpui_util::ResultExt;
use std::collections::HashSet;

/// The environment variable that puts the adapters whose name contains its value first.
pub const ADAPTER_NAME_VAR: &str = "WGPU_ADAPTER_NAME";

/// The environment variable that puts the adapters of the GPU with its PCI device ID first.
pub const DEVICE_ID_VAR: &str = "GPUI_DEVICE_ID";

/// The kind of adapters that a window tries in one pass over the groups. Each
/// adapter is of one kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AdapterKind {
    /// The adapters that something picks: see `Pick`.
    Picked,

    /// The other adapters of a GPU.
    Hardware,

    /// The other software adapters, such as WARP and llvmpipe.
    Software,
}

/// What picks an adapter. A variant goes before the variants below it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Pick {
    /// The name of the adapter contains `WGPU_ADAPTER_NAME`, case-insensitive. This
    /// also picks a software adapter.
    Name,

    /// The GPU has the device ID of `GPUI_DEVICE_ID`.
    DeviceId,

    /// The app prefers the GPU.
    App,

    /// Nothing picks the adapter.
    None,
}

/// What picks and orders the adapters of a window: the environment, the policy of
/// the app, the GPU of the compositor and the platform.
pub(crate) struct AdapterChoice<'a> {
    /// The value of `WGPU_ADAPTER_NAME`.
    adapter_name: Option<String>,

    /// The value of `GPUI_DEVICE_ID`.
    device_id: Option<u32>,

    compositor_gpu: Option<CompositorGpuHint>,
    policy: &'a dyn AdapterPolicy,

    /// Whether an integrated GPU goes before a discrete GPU. The Metal backend reports
    /// a GPU with unified memory as integrated, and the other GPUs, e.g. the discrete
    /// GPU of an Intel Mac or an eGPU, as discrete. The integrated GPU uses less power,
    /// and it cannot be unplugged. Elsewhere the discrete GPU comes first.
    prefer_integrated: bool,
}

impl AdapterChoice<'static> {
    /// The choice of a window, with the policy of the process.
    pub(crate) fn of_window(compositor_gpu: Option<CompositorGpuHint>) -> Self {
        AdapterChoice::new(compositor_gpu, adapter_policy())
    }
}

impl<'a> AdapterChoice<'a> {
    /// The choice with the adapter name and the device ID of the environment.
    pub(crate) fn new(
        compositor_gpu: Option<CompositorGpuHint>,
        policy: &'a dyn AdapterPolicy,
    ) -> Self {
        Self {
            adapter_name: adapter_name_of(std::env::var(ADAPTER_NAME_VAR).ok()),
            device_id: device_id_of_env(),
            compositor_gpu,
            policy,
            prefer_integrated: cfg!(target_vendor = "apple"),
        }
    }

    pub(crate) fn policy(&self) -> &'a dyn AdapterPolicy {
        self.policy
    }

    /// Tells whether the environment or the app can pick an adapter.
    pub(crate) fn picks_any(&self) -> bool {
        self.adapter_name.is_some()
            || self.device_id.is_some()
            || self.policy.preferred_adapter().is_some()
    }

    fn named(&self, info: &wgpu::AdapterInfo) -> bool {
        self.adapter_name
            .as_deref()
            .is_some_and(|name| name_matches(&info.name, name))
    }

    fn pick(&self, info: &wgpu::AdapterInfo) -> Pick {
        if self.named(info) {
            return Pick::Name;
        }
        if info.device_type == wgpu::DeviceType::Cpu {
            return Pick::None;
        }
        if self
            .device_id
            .is_some_and(|device| has_device(info, device))
        {
            return Pick::DeviceId;
        }
        if self.policy.preferred_adapter() == Some(info.name.as_str()) {
            return Pick::App;
        }
        Pick::None
    }

    pub(crate) fn kind_of(&self, info: &wgpu::AdapterInfo) -> AdapterKind {
        match self.pick(info) {
            Pick::None if info.device_type == wgpu::DeviceType::Cpu => AdapterKind::Software,
            Pick::None => AdapterKind::Hardware,
            Pick::Name | Pick::DeviceId | Pick::App => AdapterKind::Picked,
        }
    }

    /// The sort key of an adapter: a lower key goes first. After the pick come the GPU
    /// of the compositor, the device type and the backend.
    fn rank(&self, info: &wgpu::AdapterInfo) -> (Pick, bool, u8, bool) {
        let on_compositor = self
            .compositor_gpu
            .is_some_and(|hint| info.vendor == hint.vendor_id && has_device(info, hint.device_id));
        let native_backend = matches!(
            info.backend,
            wgpu::Backend::Vulkan | wgpu::Backend::Metal | wgpu::Backend::Dx12
        );
        (
            self.pick(info),
            !on_compositor,
            device_type_priority(info.device_type, self.prefer_integrated),
            !native_backend,
        )
    }

    /// The error of a group of backends that lists no adapter, for the reason `cause`.
    /// Such a group has no adapter of the name of `WGPU_ADAPTER_NAME`.
    pub(crate) fn no_adapter_error(&self, cause: anyhow::Error) -> ContextError {
        match &self.adapter_name {
            Some(name) => {
                log::info!("No adapters listed: {cause:#}");
                ContextError::NoAdapterNamed(name.clone())
            }
            None => ContextError::Uncategorized(cause),
        }
    }

    /// Sorts the adapters in the order of their tries. Fails when `WGPU_ADAPTER_NAME`
    /// names none of them.
    pub(crate) fn order(&self, adapters: &mut [wgpu::Adapter]) -> Result<(), ContextError> {
        if let Some(device_id) = self.device_id {
            log::info!("GPUI_DEVICE_ID filter: {device_id:#06x}");
        }
        if let Some(name) = &self.adapter_name {
            log::info!("WGPU_ADAPTER_NAME filter: {name:?}");
            if !adapters
                .iter()
                .any(|adapter| self.named(&adapter.get_info()))
            {
                return Err(ContextError::NoAdapterNamed(name.clone()));
            }
        }
        adapters.sort_by_cached_key(|adapter| self.rank(&adapter.get_info()));
        Ok(())
    }

    /// Tells whether a window tries the adapter in a pass over the adapters of `kind`.
    /// The policy sees only the adapters of that kind.
    pub(crate) fn admits(&self, info: &wgpu::AdapterInfo, kind: AdapterKind) -> bool {
        if self.kind_of(info) != kind {
            log::info!(
                "Skipping adapter of another kind than {kind:?}: {} ({:?})",
                info.name,
                info.backend
            );
            return false;
        }
        if !self.policy.admit(info, self.named(info)) {
            log::info!(
                "Skipping adapter that the app refused: {} ({:?})",
                info.name,
                info.backend
            );
            return false;
        }
        true
    }
}

/// Tells for each adapter of a group whether an earlier group of the pass listed it,
/// and adds the adapters to `listed`.
pub(crate) fn listed_before(
    infos: &[wgpu::AdapterInfo],
    listed: &mut HashSet<wgpu::AdapterInfo>,
) -> Vec<bool> {
    let before = infos.iter().map(|info| listed.contains(info)).collect();
    listed.extend(infos.iter().cloned());
    before
}

/// The adapter name of the value of `WGPU_ADAPTER_NAME`. A blank value names no
/// adapter.
fn adapter_name_of(value: Option<String>) -> Option<String> {
    value.filter(|name| !name.trim().is_empty())
}

/// The value of `GPUI_DEVICE_ID`.
fn device_id_of_env() -> Option<u32> {
    match std::env::var(DEVICE_ID_VAR) {
        Ok(value) => parse_pci_id(&value)
            .context("Failed to parse device ID from `GPUI_DEVICE_ID` environment variable")
            .log_err(),
        Err(std::env::VarError::NotPresent) => None,
        error => {
            error
                .context("Failed to read value of `GPUI_DEVICE_ID` environment variable")
                .log_err();
            None
        }
    }
}

/// Tells whether the adapter is of the GPU with the PCI device ID `device`.
fn has_device(info: &wgpu::AdapterInfo, device: u32) -> bool {
    // Backends like OpenGL report device 0 for all adapters.
    info.device != 0 && info.device == device
}

/// Tells whether `adapter` contains `name`, case-insensitive.
fn name_matches(adapter: &str, name: &str) -> bool {
    adapter.to_lowercase().contains(&name.to_lowercase())
}

/// The rank of an adapter of the given type. A lower rank is tried first. "Other"
/// ranks above "Virtual" because OpenGL seems to count as "Other".
fn device_type_priority(device_type: wgpu::DeviceType, prefer_integrated: bool) -> u8 {
    match device_type {
        wgpu::DeviceType::DiscreteGpu => u8::from(prefer_integrated),
        wgpu::DeviceType::IntegratedGpu => u8::from(!prefer_integrated),
        wgpu::DeviceType::Other => 2,
        wgpu::DeviceType::VirtualGpu => 3,
        wgpu::DeviceType::Cpu => 4,
    }
}

fn parse_pci_id(id: &str) -> anyhow::Result<u32> {
    let mut id = id.trim();

    if id.starts_with("0x") || id.starts_with("0X") {
        id = &id[2..];
    }
    let is_hex_string = id.chars().all(|c| c.is_ascii_hexdigit());
    let is_4_chars = id.len() == 4;
    anyhow::ensure!(
        is_4_chars && is_hex_string,
        "Expected a 4 digit PCI ID in hexadecimal format"
    );

    u32::from_str_radix(id, 16).context("parsing PCI ID as hex")
}

#[cfg(test)]
mod tests {
    use super::AdapterKind::{Hardware, Picked, Software};
    use super::{
        AdapterChoice, adapter_name_of, device_type_priority, listed_before, parse_pci_id,
    };
    use crate::AdapterPolicy;
    use crate::adapter_policy::DefaultPolicy;
    use crate::wgpu_context::{CompositorGpuHint, ContextError};
    use parking_lot::Mutex;

    /// A policy that refuses the adapters with one name, prefers the adapters with
    /// another, and keeps the names it saw.
    struct NamePolicy {
        refused: &'static str,
        preferred: &'static str,
        seen: Mutex<Vec<(String, bool)>>,
    }

    impl NamePolicy {
        fn new(refused: &'static str, preferred: &'static str) -> Self {
            Self {
                refused,
                preferred,
                seen: Mutex::new(Vec::new()),
            }
        }
    }

    impl AdapterPolicy for NamePolicy {
        fn admit(&self, info: &wgpu::AdapterInfo, named: bool) -> bool {
            self.seen.lock().push((info.name.clone(), named));
            info.name != self.refused
        }

        fn preferred_adapter(&self) -> Option<&str> {
            Some(self.preferred).filter(|name| !name.is_empty())
        }
    }

    /// A choice with no value of the environment.
    fn choice<'a>(
        adapter_name: Option<&str>,
        device_id: Option<u32>,
        compositor_gpu: Option<CompositorGpuHint>,
        policy: &'a dyn AdapterPolicy,
    ) -> AdapterChoice<'a> {
        AdapterChoice {
            adapter_name: adapter_name.map(str::to_owned),
            device_id,
            compositor_gpu,
            policy,
            prefer_integrated: false,
        }
    }

    #[test]
    fn the_policy_sees_each_adapter_of_the_kind_of_the_pass() {
        let adapter = |name: &str, device_type| wgpu::AdapterInfo {
            name: name.to_owned(),
            ..wgpu::AdapterInfo::new(device_type, wgpu::Backend::Vulkan)
        };
        let gpu = adapter("GPU", wgpu::DeviceType::DiscreteGpu);
        let crashing = adapter("Crashing GPU", wgpu::DeviceType::IntegratedGpu);
        let chosen = adapter("Chosen GPU", wgpu::DeviceType::IntegratedGpu);
        let software = adapter("llvmpipe", wgpu::DeviceType::Cpu);
        let warp = adapter("Chosen GPU", wgpu::DeviceType::Cpu);
        let device = wgpu::AdapterInfo {
            device: 0x1234,
            ..adapter("Device", wgpu::DeviceType::DiscreteGpu)
        };
        let policy = NamePolicy::new("Crashing GPU", "Chosen GPU");
        let app = choice(None, None, None, &policy);
        let named = choice(Some("llvm"), None, None, &policy);
        let no_policy = choice(None, None, None, &DefaultPolicy);

        assert!(app.picks_any());
        assert!(!no_policy.picks_any());
        assert!(app.admits(&gpu, Hardware));
        assert!(!app.admits(&crashing, Hardware));
        assert!(!app.admits(&software, Hardware));
        assert!(no_policy.admits(&crashing, Hardware));
        assert!(app.admits(&software, Software));
        assert!(!app.admits(&gpu, Software));
        assert!(named.admits(&software, Picked));
        assert!(!named.admits(&software, Hardware));
        assert!(!named.admits(&software, Software));
        assert!(app.admits(&chosen, Picked));
        assert!(!app.admits(&chosen, Hardware));
        assert!(!app.admits(&gpu, Picked));
        assert!(!app.admits(&warp, Picked));
        assert!(app.admits(&warp, Software));
        let by_device = choice(None, Some(0x1234), None, &DefaultPolicy);
        assert!(by_device.picks_any());
        assert!(by_device.admits(&device, Picked));
        assert!(!by_device.admits(&device, Hardware));
        assert!(!no_policy.admits(&device, Picked));
        assert_eq!(
            *policy.seen.lock(),
            [
                ("GPU".to_owned(), false),
                ("Crashing GPU".to_owned(), false),
                ("llvmpipe".to_owned(), false),
                ("llvmpipe".to_owned(), true),
                ("Chosen GPU".to_owned(), false),
                ("Chosen GPU".to_owned(), false),
            ]
        );
    }

    /// A group that lists no adapters, for example one with no surface, has no adapter of
    /// the name. So it gives the error of a missing name, which keeps the native renderer
    /// from a start on the wrong GPU.
    #[test]
    fn a_group_with_no_adapters_has_none_of_the_name() {
        let named = choice(Some("GPU"), None, None, &DefaultPolicy);
        let error = named.no_adapter_error(anyhow::anyhow!("No surface"));
        assert!(
            matches!(&error, ContextError::NoAdapterNamed(name) if name == "GPU"),
            "{error}"
        );
        let unnamed = choice(None, None, None, &DefaultPolicy);
        let error = unnamed.no_adapter_error(anyhow::anyhow!("No surface"));
        assert!(matches!(&error, ContextError::Uncategorized(_)), "{error}");
    }

    #[test]
    fn a_blank_adapter_name_names_no_adapter() {
        assert_eq!(adapter_name_of(None), None);
        assert_eq!(adapter_name_of(Some(String::new())), None);
        assert_eq!(adapter_name_of(Some(" \t".to_owned())), None);
        assert_eq!(
            adapter_name_of(Some("Intel".to_owned())).as_deref(),
            Some("Intel")
        );
    }

    /// The DX12 group with FXC follows the one with DXC. It tries only the adapters
    /// that the group with DXC hides, and a group tries an adapter that it lists twice.
    #[test]
    fn a_group_skips_the_adapters_of_an_earlier_group() {
        let adapter = |name: &str, device_type| wgpu::AdapterInfo {
            name: name.to_owned(),
            ..wgpu::AdapterInfo::new(device_type, wgpu::Backend::Dx12)
        };
        let gpu = adapter("GPU", wgpu::DeviceType::DiscreteGpu);
        let old = adapter("Shader model 5.1 GPU", wgpu::DeviceType::IntegratedGpu);
        let warp = adapter("Microsoft Basic Render Driver", wgpu::DeviceType::Cpu);
        let mut listed = std::collections::HashSet::new();

        let dxc = [gpu.clone(), gpu.clone(), warp.clone()];
        assert_eq!(listed_before(&dxc, &mut listed), [false, false, false]);
        assert_eq!(
            listed_before(&[gpu, old, warp], &mut listed),
            [true, false, true]
        );
    }

    /// A hybrid laptop: the integrated GPU drives the display, the discrete GPU
    /// is idle.
    #[test]
    fn a_hybrid_laptop_ranks_its_gpus() {
        let adapter = |name: &str, vendor, device, device_type| wgpu::AdapterInfo {
            name: name.to_owned(),
            vendor,
            device,
            ..wgpu::AdapterInfo::new(device_type, wgpu::Backend::Vulkan)
        };
        let integrated = adapter(
            "Integrated GPU",
            0x1111,
            0x1112,
            wgpu::DeviceType::IntegratedGpu,
        );
        let discrete = adapter(
            "Discrete GPU",
            0x2221,
            0x2222,
            wgpu::DeviceType::DiscreteGpu,
        );
        let first = |choice: AdapterChoice| {
            [&integrated, &discrete]
                .into_iter()
                .min_by_key(|info| choice.rank(info))
                .unwrap()
                .device
        };
        let display = Some(CompositorGpuHint {
            vendor_id: 0x1111,
            device_id: 0x1112,
        });
        let none = &DefaultPolicy;

        assert_eq!(first(choice(None, None, None, none)), discrete.device);
        assert_eq!(first(choice(None, None, display, none)), integrated.device);
        assert_eq!(
            first(choice(None, Some(0x2222), display, none)),
            discrete.device
        );
        assert_eq!(
            first(choice(Some("discrete"), None, display, none)),
            discrete.device
        );
        assert_eq!(
            first(choice(Some("integrated"), Some(0x2222), None, none)),
            integrated.device
        );
        assert_eq!(
            first(choice(Some("other"), None, None, none)),
            discrete.device
        );
        let prefers_integrated = NamePolicy::new("", "Integrated GPU");
        let prefers_discrete = NamePolicy::new("", "Discrete GPU");
        assert_eq!(
            first(choice(None, None, None, &prefers_integrated)),
            integrated.device
        );
        assert_eq!(
            first(choice(None, None, display, &prefers_discrete)),
            discrete.device,
            "the preference of the app goes before the display GPU"
        );
        assert_eq!(
            first(choice(None, Some(0x2222), None, &prefers_integrated)),
            discrete.device,
            "GPUI_DEVICE_ID goes before the preference of the app"
        );
        let named = choice(Some("integrated gpu"), None, None, none);
        assert!(named.named(&integrated));
        assert!(!named.named(&discrete));
    }

    #[test]
    fn apple_tries_the_integrated_gpu_first() {
        let order = |prefer_integrated| {
            let mut types = [
                wgpu::DeviceType::Cpu,
                wgpu::DeviceType::DiscreteGpu,
                wgpu::DeviceType::IntegratedGpu,
            ];
            types.sort_by_key(|&device_type| device_type_priority(device_type, prefer_integrated));
            types
        };
        assert_eq!(
            order(true),
            [
                wgpu::DeviceType::IntegratedGpu,
                wgpu::DeviceType::DiscreteGpu,
                wgpu::DeviceType::Cpu
            ]
        );
        assert_eq!(
            order(false),
            [
                wgpu::DeviceType::DiscreteGpu,
                wgpu::DeviceType::IntegratedGpu,
                wgpu::DeviceType::Cpu
            ]
        );
    }

    #[test]
    fn test_parse_device_id() {
        assert!(parse_pci_id("0xABCD").is_ok());
        assert!(parse_pci_id("ABCD").is_ok());
        assert!(parse_pci_id("abcd").is_ok());
        assert!(parse_pci_id("1234").is_ok());
        assert!(parse_pci_id("123").is_err());
        assert_eq!(
            parse_pci_id(&format!("{:x}", 0x1234)).unwrap(),
            parse_pci_id(&format!("{:X}", 0x1234)).unwrap(),
        );

        assert_eq!(
            parse_pci_id(&format!("{:#x}", 0x1234)).unwrap(),
            parse_pci_id(&format!("{:#X}", 0x1234)).unwrap(),
        );
    }
}
