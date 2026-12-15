//! The specs of the GPU of a wgpu adapter.

use gpui::{GpuSpecs, GraphicsApi};

pub(crate) fn of_adapter(info: &wgpu::AdapterInfo) -> GpuSpecs {
    GpuSpecs {
        is_software_emulated: info.device_type == wgpu::DeviceType::Cpu,
        device_name: info.name.clone(),
        driver_name: info.driver.clone(),
        driver_info: info.driver_info.clone(),
        api: match info.backend {
            wgpu::Backend::Noop => None,
            wgpu::Backend::Vulkan => Some(GraphicsApi::Vulkan),
            wgpu::Backend::Metal => Some(GraphicsApi::Metal),
            wgpu::Backend::Dx12 => Some(GraphicsApi::Direct3D12),
            wgpu::Backend::Gl => Some(GraphicsApi::OpenGl),
            wgpu::Backend::BrowserWebGpu => Some(GraphicsApi::WebGpu),
        },
        unified_memory: unified_memory(info.device_type),
    }
}

/// An integrated GPU and a GPU on the CPU have no memory of their own: the
/// memory of the system is their memory.
pub(crate) fn unified_memory(device_type: wgpu::DeviceType) -> bool {
    matches!(
        device_type,
        wgpu::DeviceType::IntegratedGpu | wgpu::DeviceType::Cpu
    )
}
