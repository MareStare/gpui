//! The memory that the process uses on the GPU of a renderer. Each read asks
//! the driver about the adapter of the renderer.

use std::sync::Arc;

use gpui::{GpuMemory, GpuMemoryReader};

/// A reader of the memory of the process on the adapter of `device`. `None`
/// when its backend cannot tell the memory.
pub(crate) fn wgpu_reader(
    adapter: &wgpu::Adapter,
    device: &Arc<wgpu::Device>,
) -> Option<GpuMemoryReader> {
    let info = adapter.get_info();
    // An integrated GPU has no memory of its own: the memory of the system is
    // its memory.
    let unified = matches!(
        info.device_type,
        wgpu::DeviceType::IntegratedGpu | wgpu::DeviceType::Cpu
    );
    match info.backend {
        #[cfg(windows)]
        wgpu::Backend::Dx12 => {
            // SAFETY: the raw adapter is only queried.
            let adapter = unsafe { adapter.as_hal::<wgpu::hal::api::Dx12>() }?;
            Some(dxgi_reader((**adapter.raw_adapter()).clone()))
        }
        #[cfg(any(windows, target_os = "linux", target_os = "freebsd"))]
        wgpu::Backend::Vulkan => {
            let reader = vulkan_reader(device, unified);
            #[cfg(target_os = "linux")]
            let reader = reader.or_else(|| drm::reader(info.device_pci_bus_id, unified));
            reader
        }
        #[cfg(target_vendor = "apple")]
        wgpu::Backend::Metal => {
            // SAFETY: the raw device is only queried.
            let device = unsafe { device.as_hal::<wgpu::hal::api::Metal>() }?;
            Some(metal_reader(device.raw_device()))
        }
        _ => {
            let _ = (device, unified);
            None
        }
    }
}

/// Reads the local segment group of the adapter. It is the own memory of a
/// discrete GPU, and the system memory of an integrated GPU:
/// <https://learn.microsoft.com/en-us/windows/win32/api/dxgi1_4/nf-dxgi1_4-idxgiadapter3-queryvideomemoryinfo>.
/// The reader keeps the adapter, which keeps no device.
#[cfg(windows)]
pub fn dxgi_reader(adapter: windows::Win32::Graphics::Dxgi::IDXGIAdapter3) -> GpuMemoryReader {
    use windows::Win32::Graphics::Dxgi::{
        DXGI_MEMORY_SEGMENT_GROUP_LOCAL, DXGI_QUERY_VIDEO_MEMORY_INFO,
    };
    GpuMemoryReader::new(move || {
        let mut info = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
        // SAFETY: the out pointer is valid for the call. Node 0 is the only
        // node of an adapter that is not linked to others.
        unsafe { adapter.QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &raw mut info) }
            .ok()?;
        Some(GpuMemory {
            used: info.CurrentUsage,
            budget: Some(info.Budget),
        })
    })
}

/// Reads the resources of the Metal device. Its objects are shared in a
/// process, so they count all resources of the process on the GPU:
/// <https://developer.apple.com/documentation/metal/mtldevice/currentallocatedsize>.
/// The budget is the working set that the device can keep with good
/// performance:
/// <https://developer.apple.com/documentation/metal/mtldevice/recommendedmaxworkingsetsize>.
/// A read after the device drops gives `None`.
#[cfg(target_vendor = "apple")]
pub fn metal_reader(
    device: &objc2::rc::Retained<objc2::runtime::ProtocolObject<dyn objc2_metal::MTLDevice>>,
) -> GpuMemoryReader {
    use objc2_metal::MTLDevice as _;
    let device = objc2::rc::Weak::from_retained(device);
    GpuMemoryReader::new(move || {
        let device = device.load()?;
        Some(GpuMemory {
            used: device.currentAllocatedSize() as u64,
            budget: Some(device.recommendedMaxWorkingSetSize()),
        })
    })
}

/// Reads the heaps of the device from `VK_EXT_memory_budget`:
/// <https://registry.khronos.org/vulkan/specs/latest/man/html/VkPhysicalDeviceMemoryBudgetPropertiesEXT.html>.
/// On a discrete GPU it reads the use of each device-local heap, and the
/// budget of the largest one: a driver can list a small device-local heap
/// that is a window into the large one, as the BAR heap of NVIDIA. On an
/// integrated GPU it reads all heaps, which are system memory. `None` when
/// wgpu does not enable the extension. A read after the device drops gives `None`.
#[cfg(any(windows, target_os = "linux", target_os = "freebsd"))]
fn vulkan_reader(device: &Arc<wgpu::Device>, unified: bool) -> Option<GpuMemoryReader> {
    use ash::{ext::memory_budget, vk};
    let (used_heaps, budget_heaps): (Vec<usize>, Vec<usize>) = {
        // SAFETY: the raw handles are only queried.
        let hal = unsafe { device.as_hal::<wgpu::hal::api::Vulkan>() }?;
        let instance = hal.shared_instance();
        let budget = hal
            .enabled_device_extensions()
            .contains(&memory_budget::NAME);
        if !budget || instance.instance_api_version() < vk::API_VERSION_1_1 {
            return None;
        }
        // SAFETY: the physical device belongs to the instance.
        let memory = unsafe {
            instance
                .raw_instance()
                .get_physical_device_memory_properties(hal.raw_physical_device())
        };
        let heaps = &memory.memory_heaps[..memory.memory_heap_count as usize];
        let counted: Vec<usize> = (0..heaps.len())
            .filter(|&i| unified || heaps[i].flags.contains(vk::MemoryHeapFlags::DEVICE_LOCAL))
            .collect();
        let budget_heaps = if unified {
            counted.clone()
        } else {
            counted
                .iter()
                .copied()
                .max_by_key(|&i| heaps[i].size)
                .into_iter()
                .collect()
        };
        (counted, budget_heaps)
    };
    // A reader that outlives the renderer must not keep its device: the device can be
    // lost, and a device that drops with the thread locals of a thread aborts.
    let device = Arc::downgrade(device);
    Some(GpuMemoryReader::new(move || {
        let device = device.upgrade()?;
        // SAFETY: the raw handles are only queried.
        let device = unsafe { device.as_hal::<wgpu::hal::api::Vulkan>() }?;
        let mut budget = vk::PhysicalDeviceMemoryBudgetPropertiesEXT::default();
        let mut properties = vk::PhysicalDeviceMemoryProperties2::default().push_next(&mut budget);
        // SAFETY: the physical device belongs to the instance, and the
        // instance has Vulkan 1.1.
        unsafe {
            device
                .shared_instance()
                .raw_instance()
                .get_physical_device_memory_properties2(
                    device.raw_physical_device(),
                    &mut properties,
                );
        }
        Some(GpuMemory {
            used: used_heaps.iter().map(|&i| budget.heap_usage[i]).sum(),
            budget: Some(budget_heaps.iter().map(|&i| budget.heap_budget[i]).sum()),
        })
    }))
}

#[cfg(all(test, any(windows, target_os = "linux", target_os = "freebsd")))]
mod tests {
    use std::sync::Arc;

    use crate::WgpuContext;

    #[test]
    fn a_reader_keeps_no_device_alive() {
        let instance = WgpuContext::headless_instance();
        let adapters = gpui::block_on(instance.enumerate_adapters(wgpu::Backends::VULKAN));
        let Some(adapter) = adapters.into_iter().next() else {
            eprintln!("The host has no Vulkan adapter. The test checks nothing.");
            return;
        };
        let (device, queue, ..) = gpui::block_on(WgpuContext::create_device(&adapter)).unwrap();
        let device = Arc::new(device);
        let Some(reader) = super::vulkan_reader(&device, false) else {
            eprintln!("The driver tells no memory budget. The test checks nothing.");
            return;
        };
        assert!(reader.read().is_some());
        drop((device, queue));
        assert_eq!(reader.read(), None);
    }
}

/// The memory of the DRM clients of the process on one GPU, for a Vulkan
/// driver without `VK_EXT_memory_budget`.
#[cfg(target_os = "linux")]
mod drm {
    use std::collections::HashSet;

    use gpui::{GpuMemory, GpuMemoryReader};

    /// Reads the memory of the clients of the GPU at the PCI bus
    /// `pci_bus_id`. It counts the regions in the own memory of a discrete
    /// GPU, and all regions of an integrated GPU. DRM tells no budget. `None`
    /// when the bus is unknown.
    pub(super) fn reader(pci_bus_id: String, unified: bool) -> Option<GpuMemoryReader> {
        if pci_bus_id.is_empty() {
            return None;
        }
        Some(GpuMemoryReader::new(move || {
            let files = std::fs::read_dir("/proc/self/fdinfo").ok()?;
            let infos = files.filter_map(|file| std::fs::read_to_string(file.ok()?.path()).ok());
            let used = clients_memory(infos, &pci_bus_id, unified)?;
            Some(GpuMemory { used, budget: None })
        }))
    }

    /// The sum of the resident memory of each client of the GPU in the
    /// `fdinfo` text of the files of a process. Each client counts once,
    /// whatever count of files it has open. The keys are in
    /// <https://docs.kernel.org/gpu/drm-usage-stats.html>:
    /// `drm-resident-<region>` for each memory region of the client, or the
    /// older `drm-memory-<region>` of amdgpu. The drivers name the own memory
    /// of a GPU `vram` (amdgpu, xe) or `local` (i915).
    pub(super) fn clients_memory(
        infos: impl IntoIterator<Item = String>,
        pci_bus_id: &str,
        unified: bool,
    ) -> Option<u64> {
        let mut clients = HashSet::new();
        let mut total = None::<u64>;
        for info in infos {
            let mut client = None;
            let mut pdev = None;
            let mut resident = None::<u64>;
            let mut memory = None::<u64>;
            for (key, value) in info.lines().filter_map(|line| line.split_once(':')) {
                let value = value.trim();
                let region = |prefix| {
                    let region: &str = key.strip_prefix(prefix)?;
                    let counted =
                        unified || ["vram", "local"].iter().any(|own| region.starts_with(own));
                    counted.then(|| size(value).unwrap_or(0))
                };
                match key {
                    "drm-pdev" => pdev = Some(value),
                    "drm-client-id" => client = Some(value),
                    _ => {
                        if let Some(bytes) = region("drm-resident-") {
                            *resident.get_or_insert(0) += bytes;
                        } else if let Some(bytes) = region("drm-memory-") {
                            *memory.get_or_insert(0) += bytes;
                        }
                    }
                }
            }
            if pdev == Some(pci_bus_id)
                && let Some(client) = client
                && clients.insert(client.to_owned())
                && let Some(bytes) = resident.or(memory)
            {
                *total.get_or_insert(0) += bytes;
            }
        }
        total
    }

    /// A size of `fdinfo`: a count of bytes with an optional unit.
    fn size(value: &str) -> Option<u64> {
        let (count, unit) = value.split_once(' ').unwrap_or((value, ""));
        let unit = match unit.trim() {
            "" => 1,
            "KiB" => 1 << 10,
            "MiB" => 1 << 20,
            "GiB" => 1 << 30,
            _ => return None,
        };
        count.parse::<u64>().ok()?.checked_mul(unit)
    }

    #[cfg(test)]
    mod tests {
        #[test]
        fn each_client_of_the_gpu_counts_once() {
            let amdgpu = |client: u32, vram: &str| {
                format!(
                    "pos:\t0\nflags:\t02100002\ndrm-driver:\tamdgpu\ndrm-pdev:\t0000:03:00.0\n\
                     drm-client-id:\t{client}\ndrm-memory-vram:\t{vram}\ndrm-memory-gtt:\t2048 KiB\n"
                )
            };
            let i915 = "drm-driver:\ti915\ndrm-pdev:\t0000:00:02.0\ndrm-client-id:\t7\n\
                        drm-total-system0:\t9 MiB\ndrm-resident-system0:\t3 MiB\n\
                        drm-resident-stolen-system0:\t0\n";
            let infos = || {
                [
                    "pos:\t0\nflags:\t02\n".to_owned(),
                    amdgpu(5, "1024 KiB"),
                    // Another file of the same client.
                    amdgpu(5, "1024 KiB"),
                    amdgpu(6, "1 MiB"),
                    i915.to_owned(),
                ]
            };
            // The VRAM of each amdgpu client, with no GTT.
            assert_eq!(
                super::clients_memory(infos(), "0000:03:00.0", false),
                Some(2 << 20)
            );
            // All regions of the integrated GPU.
            assert_eq!(
                super::clients_memory(infos(), "0000:00:02.0", true),
                Some(3 << 20)
            );
            assert_eq!(super::clients_memory(infos(), "0000:04:00.0", false), None);
        }
    }
}
