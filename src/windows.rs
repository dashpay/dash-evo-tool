#[cfg(target_os = "windows")]
pub(super) async fn configure_wgpu(options: &mut eframe::WgpuConfiguration) {
    use eframe::{egui_wgpu::WgpuSetup, wgpu};

    let WgpuSetup::CreateNew(setup) = &mut options.wgpu_setup else {
        return;
    };
    // eframe has already parsed WGPU_BACKEND with wgpu's environment handling.
    let override_backends = std::env::var("WGPU_BACKEND")
        .is_ok()
        .then_some(setup.instance_descriptor.backends);
    setup.instance_descriptor.backends = select_windows_backends(override_backends, async || {
        // A combined backend mask would initialize Vulkan even if DX12 works.
        let mut dx12_setup = setup.clone();
        dx12_setup.instance_descriptor.backends = wgpu::Backends::DX12;
        let instance = WgpuSetup::from(dx12_setup).new_instance().await;
        instance
            .request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: setup.power_preference,
                ..Default::default()
            })
            .await
            .is_ok()
    })
    .await;
}

async fn select_windows_backends(
    override_backends: Option<eframe::wgpu::Backends>,
    dx12_available: impl AsyncFnOnce() -> bool,
) -> eframe::wgpu::Backends {
    use eframe::wgpu::Backends;

    if let Some(backends) = override_backends {
        backends
    } else if dx12_available().await {
        Backends::DX12
    } else {
        Backends::VULKAN | Backends::GL
    }
}

#[cfg(test)]
mod tests {
    use super::select_windows_backends;
    use eframe::wgpu::Backends;
    use futures::executor::block_on;

    #[test]
    fn windows_backends_prefer_dx12() {
        assert_eq!(
            block_on(select_windows_backends(None, async || true)),
            Backends::DX12
        );
    }

    #[test]
    fn windows_backends_keep_vulkan_and_gl_without_dx12() {
        assert_eq!(
            block_on(select_windows_backends(None, async || false)),
            Backends::VULKAN | Backends::GL
        );
    }

    #[test]
    fn windows_backends_honor_override_without_probing_dx12() {
        let backends = Backends::GL;
        assert_eq!(
            block_on(select_windows_backends(Some(backends), async || {
                panic!("an explicit override must skip the DX12 probe")
            })),
            backends
        );
    }
}
