#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

use dash_evo_tool::context::SDK_THREAD_STACK_SIZE;
use dash_evo_tool::*;
use std::process::ExitCode;

use crate::boot::prepare_environment;
use crate::cpu_compatibility::check_cpu_compatibility;
use crate::logging::{
    capture_stderr_to_file, install_alt_signal_stack, install_fatal_signal_handler,
    install_panic_hook, report_startup_failure,
};

/// How long the process may outlive the closed window for blocking work that
/// is still running. See the call site in [`main`].
const POST_CLOSE_SHUTDOWN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

fn main() -> ExitCode {
    // First, so a panic in environment setup, before the logger exists, does
    // not reach the default hook, which prints the formatted panic message.
    install_panic_hook();
    // Single owner of dir/env/logger setup; runs again in the boot steps
    // below, where the logger's `Once` guard makes the repeat a no-op. A
    // failure here is shown in the startup failure window and named on the
    // terminal; the I/O error carries no secrets.
    let environment = prepare_environment()
        .map_err(crate::backend_task::error::TaskError::from_prepare_environment_error);
    // Redirect stderr into det.log so native crashes (SIGSEGV, abort, OOM)
    // that bypass the tracing panic hook still leave evidence on disk, then
    // mark which fatal signal fired. Both must run before the eframe/tokio
    // runtime starts.
    capture_stderr_to_file();
    install_fatal_signal_handler();
    tracing::info!(
        version = VERSION,
        data_dir = ?environment.as_ref().ok(),
        "Starting dash-evo-tool"
    );
    check_cpu_compatibility();
    // Initialize the multi-threaded Tokio runtime shared by all backend tasks
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(12)
        .thread_stack_size(SDK_THREAD_STACK_SIZE)
        // Each worker/blocking thread needs its own alternate signal stack.
        .on_thread_start(install_alt_signal_stack)
        .enable_all()
        .build();
    let runtime = match runtime {
        Ok(runtime) => runtime,
        Err(error) => {
            tracing::error!(?error, "Could not start the async runtime");
            report_startup_failure(&[&error]);
            return ExitCode::FAILURE;
        }
    };

    // Boot steps that need no window run first: the window saves its state
    // into the profile only when they succeed, never for a failed launch
    // (e.g. a second instance) that would overwrite another's `app.ron`.
    let mut startup = {
        let _runtime = runtime.enter();
        crate::boot::Startup::prepare(environment)
    };

    // Run the native application. `startup` stays here so its failure is
    // still reported if eframe fails before the app is created.
    let outcome = crate::boot::StartupOutcome::default();
    let result = runtime.block_on(start(&mut startup, outcome.clone()));
    // Dropping the runtime would wait without limit for blocking work the app's
    // own shutdown already gave up on, leaving a process with no window that
    // can still hold the secret vault's lock and block a relaunch. Anything
    // still running here has overrun its shutdown budget, and SQLite rolls
    // back a transaction that process exit cuts short.
    runtime.shutdown_timeout(POST_CLOSE_SHUTDOWN_TIMEOUT);
    if let Err(e) = &result {
        tracing::error!(error = ?e, "Dash Evo Tool failed to start");
        // Free the vault and database before the dialog below: it blocks, and
        // a restart while it is up must not find them held.
        startup.release();
    }
    if result.is_err() || outcome.failed() {
        // Notice to the real terminal, independent of tracing (fd 2 is
        // redirected into det.log, so this writes to the preserved stderr).
        // The shown failure carries the boot error; the startup error alone
        // covers a failure before the app was built.
        let shown = outcome.shown_failure();
        let mut causes: Vec<&dyn std::error::Error> = Vec::new();
        if let Some(notice) = &shown {
            causes.push(notice);
        } else if let Some(error) = startup.error() {
            causes.push(error);
        }
        if let Err(error) = &result {
            causes.push(error);
        }
        report_startup_failure(&causes);
        // Only now: the dialog points the user to the log, which holds the
        // causes once they are reported. It explains a window that never
        // opened, so an eframe error after the app was built gets none.
        if let Err(error) = &result
            && !outcome.window_opened()
        {
            crate::boot::show_window_failure_dialog(error);
        }
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

fn load_icon() -> egui::IconData {
    let icon_bytes = include_bytes!("../assets/DET_LOGO.png");
    let image = image::load_from_memory(icon_bytes)
        .expect("Failed to load icon")
        .to_rgba8();
    // Windows can ignore overly large icons; keep a reasonable size.
    let image = image::imageops::resize(&image, 64, 64, image::imageops::FilterType::Lanczos3);
    let (width, height) = image.dimensions();
    egui::IconData {
        rgba: image.to_vec(),
        width,
        height,
    }
}

async fn start(
    startup: &mut crate::boot::Startup,
    outcome: crate::boot::StartupOutcome,
) -> Result<(), eframe::Error> {
    // Load icon for the window
    let icon_data = load_icon();
    let native_options = eframe::NativeOptions {
        // Persist window size and position
        persist_window: startup.persist_window(),
        centered: true, // Center window on startup if not maximized
        // Without a data folder this is None, and eframe 0.37 falls back to its
        // default storage folder: it creates that folder (empty) at start-up.
        // Nothing is written there, because the failure dialog persists no
        // egui memory and window geometry is off (`BootApp::persist_egui_memory`).
        persistence_path: startup.persistence_path(),
        viewport: egui::ViewportBuilder::default()
            .with_icon(icon_data)
            .with_app_id("org.dash.DashEvoTool")
            // Only takes effect on a genuine first launch: once `persist_window`
            // has written window geometry to `app.ron`, the persisted state
            // (size/maximized/fullscreen) unconditionally overrides this on
            // every later run. Without it, winit falls back to its own small
            // platform-default size, which doesn't fit the onboarding page.
            .with_maximized(true),
        // Use wgpu instead of glow (OpenGL) to avoid platform-specific rendering
        // issues, e.g. NSOpenGLContext idle/sleep crashes on macOS (#629)
        renderer: eframe::Renderer::Wgpu,
        ..Default::default()
    };

    #[cfg(target_os = "windows")]
    let native_options = {
        let mut options = native_options;
        configure_windows_wgpu(&mut options.wgpu_options).await;
        options
    };

    eframe::run_native(
        &format!("Dash Evo Tool v{}", VERSION),
        native_options,
        Box::new(move |cc| Ok(Box::new(startup.boot(cc.egui_ctx.clone(), &outcome)))),
    )
}

#[cfg(target_os = "windows")]
async fn configure_windows_wgpu(options: &mut eframe::WgpuConfiguration) {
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

#[cfg(any(target_os = "windows", test))]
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
        Backends::VULKAN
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
    fn windows_backends_fall_back_to_vulkan_without_dx12() {
        assert_eq!(
            block_on(select_windows_backends(None, async || false)),
            Backends::VULKAN
        );
    }

    #[test]
    fn windows_backends_honor_override_without_probing_dx12() {
        let backends = Backends::VULKAN | Backends::GL;
        assert_eq!(
            block_on(select_windows_backends(Some(backends), async || {
                panic!("an explicit override must skip the DX12 probe")
            })),
            backends
        );
    }
}
