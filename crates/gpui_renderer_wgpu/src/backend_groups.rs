//! The groups of backends that a window tries, each in an instance of its own.

use crate::adapter_policy::adapter_policy;

/// The backends that the windows try in one instance, with the options of the instance.
#[derive(Clone, Debug)]
pub struct BackendGroup {
    pub backends: wgpu::Backends,
    pub options: wgpu::BackendOptions,
}

impl BackendGroup {
    /// The groups that a window tries in turn. `WGPU_BACKEND` overrides the backends,
    /// e.g. `dx12` or `vulkan`. Apple platforms have Metal only.
    ///
    /// On Windows, each backend gets an instance of its own, also the backends of
    /// `WGPU_BACKEND`. The NVIDIA driver can crash the process when an instance with the
    /// Vulkan and DX12 backends drops after it made a device: a driver thread that starts
    /// late jumps through freed state. DX12 comes before Vulkan. The window manager of
    /// Windows composes DXGI swapchains, and Vulkan drivers present to a window on their
    /// own path. On a display of an NVIDIA GPU, that path shows black frames while the
    /// window moves. A DX12 start costs 200 to 400 ms more on an integrated GPU.
    pub(crate) fn of_windows() -> Vec<Self> {
        let from_env = wgpu::Backends::from_env();
        let backends = if cfg!(windows) {
            one_backend_each(from_env.unwrap_or(wgpu::Backends::DX12 | wgpu::Backends::VULKAN))
        } else if cfg!(target_vendor = "apple") {
            vec![from_env.unwrap_or(wgpu::Backends::METAL)]
        } else {
            vec![from_env.unwrap_or(wgpu::Backends::VULKAN | wgpu::Backends::GL)]
        };
        Self::of(backends)
    }

    /// The groups of `backends`, with the backend options of the policy of the app. A
    /// DX12 group that compiles with DXC is followed by one that compiles with FXC, for
    /// an adapter without shader model 6.0.
    pub fn of(backends: Vec<wgpu::Backends>) -> Vec<Self> {
        with_fxc_after_dxc(backends, &adapter_policy().backend_options())
    }
}

impl std::fmt::Display for BackendGroup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}", self.backends)?;
        if self.backends.contains(wgpu::Backends::DX12) {
            write!(f, " with {:?}", self.options.dx12.shader_compiler)?;
        }
        Ok(())
    }
}

/// A group for each set of `backends` with `options`. DXC needs shader model 6.0, and
/// wgpu hides a DX12 adapter without it from an instance that compiles with DXC:
/// <https://github.com/gfx-rs/wgpu/blob/c1581b33f57e9fa48a2fa9dcaa2f7d367abd4951/wgpu-hal/src/dx12/adapter.rs#L503-L515>.
/// This is by design, so no upstream issue is filed. A DX12 group that compiles with
/// FXC follows each one that compiles with DXC.
fn with_fxc_after_dxc(
    backends: Vec<wgpu::Backends>,
    options: &wgpu::BackendOptions,
) -> Vec<BackendGroup> {
    let fxc = wgpu::BackendOptions {
        dx12: wgpu::Dx12BackendOptions {
            shader_compiler: wgpu::Dx12Compiler::Fxc,
            ..options.dx12.clone()
        },
        ..options.clone()
    };
    let dxc = !matches!(options.dx12.shader_compiler, wgpu::Dx12Compiler::Fxc);
    backends
        .into_iter()
        .flat_map(|backends| {
            let group = BackendGroup {
                backends,
                options: options.clone(),
            };
            let fallback = (dxc && backends.contains(wgpu::Backends::DX12)).then(|| BackendGroup {
                backends,
                options: fxc.clone(),
            });
            std::iter::once(group).chain(fallback)
        })
        .collect()
}

/// Each backend of `backends` as a group of its own: DX12, Vulkan and GL first, then the
/// others.
fn one_backend_each(backends: wgpu::Backends) -> Vec<wgpu::Backends> {
    const PREFERRED: [wgpu::Backends; 3] = [
        wgpu::Backends::DX12,
        wgpu::Backends::VULKAN,
        wgpu::Backends::GL,
    ];
    let mut groups: Vec<_> = backends.iter().collect();
    groups.sort_by_key(|group| {
        PREFERRED
            .iter()
            .position(|preferred| preferred == group)
            .unwrap_or(PREFERRED.len())
    });
    groups
}

#[cfg(test)]
mod tests {
    use super::{one_backend_each, with_fxc_after_dxc};
    use wgpu::{BackendOptions, Backends, Dx12BackendOptions, Dx12Compiler};

    fn compiling_with(shader_compiler: Dx12Compiler) -> BackendOptions {
        BackendOptions {
            dx12: Dx12BackendOptions {
                shader_compiler,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn a_dx12_group_with_fxc_follows_each_one_with_dxc() {
        let dxc = compiling_with(Dx12Compiler::DynamicDxc {
            dxc_path: "dxcompiler.dll".into(),
        });
        let groups = with_fxc_after_dxc(vec![Backends::DX12, Backends::VULKAN], &dxc);
        let backends: Vec<_> = groups.iter().map(|group| group.backends).collect();
        assert_eq!(backends, [Backends::DX12, Backends::DX12, Backends::VULKAN]);
        assert!(matches!(
            groups[0].options.dx12.shader_compiler,
            Dx12Compiler::DynamicDxc { .. }
        ));
        assert!(matches!(
            groups[1].options.dx12.shader_compiler,
            Dx12Compiler::Fxc
        ));

        let fxc = compiling_with(Dx12Compiler::Fxc);
        assert_eq!(with_fxc_after_dxc(vec![Backends::DX12], &fxc).len(), 1);
    }

    #[test]
    fn each_backend_gets_an_instance_of_its_own() {
        assert_eq!(
            one_backend_each(Backends::DX12 | Backends::VULKAN),
            [Backends::DX12, Backends::VULKAN]
        );
        assert_eq!(
            one_backend_each(Backends::all()),
            [
                Backends::DX12,
                Backends::VULKAN,
                Backends::GL,
                Backends::NOOP,
                Backends::METAL,
                Backends::BROWSER_WEBGPU,
            ]
        );
        assert_eq!(one_backend_each(Backends::DX12), [Backends::DX12]);
        assert!(one_backend_each(Backends::empty()).is_empty());
    }
}
