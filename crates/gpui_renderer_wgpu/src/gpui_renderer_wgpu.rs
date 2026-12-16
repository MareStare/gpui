#[cfg(not(target_family = "wasm"))]
mod adapter_choice;
#[cfg(not(target_family = "wasm"))]
mod adapter_policy;
#[cfg(not(target_family = "wasm"))]
mod backend_groups;
mod cosmic_text_system;
#[cfg(not(target_family = "wasm"))]
mod device_retry;
mod frame_failures;
#[cfg(not(target_family = "wasm"))]
mod gpu_memory;
mod gpu_specs;
#[cfg(not(target_family = "wasm"))]
mod renderer_choice;
mod startup_log;
mod wgpu_atlas;
mod wgpu_context;
mod wgpu_custom_surface;
mod wgpu_renderer;
#[cfg(not(target_family = "wasm"))]
mod window_renderer;

#[cfg(not(target_family = "wasm"))]
pub use adapter_choice::{ADAPTER_NAME_VAR, DEVICE_ID_VAR};
#[cfg(not(target_family = "wasm"))]
pub use adapter_policy::{AdapterPolicy, set_adapter_policy};
#[cfg(not(target_family = "wasm"))]
pub use backend_groups::BackendGroup;
pub use cosmic_text_system::*;
#[cfg(windows)]
pub use gpu_memory::dxgi_reader;
#[cfg(target_vendor = "apple")]
pub use gpu_memory::metal_reader;
pub use wgpu;
pub use wgpu_atlas::*;
pub use wgpu_context::*;
pub use wgpu_custom_surface::{WgpuSurface, WgpuSurfaceFrame, wgpu_custom_surface};
#[cfg(any(test, headless_renderer))]
pub use wgpu_renderer::WgpuHeadlessRenderer;
pub use wgpu_renderer::{GpuContext, TextContrast, WgpuRenderer, WgpuSurfaceConfig};
#[cfg(not(target_family = "wasm"))]
pub use window_renderer::{NativeRenderer, WgpuWindowRenderer, WindowRenderer};
