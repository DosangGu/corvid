#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
mod config;
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
mod connection;
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
mod error_format;
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
mod host_registry;
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
mod platform;
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
mod plugin_host;
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
mod remote_service_events;
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
mod terminal;
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
mod ui;
mod windows;
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
mod workspace;

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn main() {
    eprintln!("The Corvid Desktop terminal workspace requires Windows or Linux.");
    std::process::exit(1);
}

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
fn main() -> anyhow::Result<std::process::ExitCode> {
    if let Some(code) = corvid_tui::run_daemon_helper() {
        return Ok(code);
    }

    #[cfg(target_os = "macos")]
    corvid_update::macos::use_registered_desktop()?;

    use std::path::PathBuf;

    use clap::Parser;
    use config::{appearance, command_history, desktop_font, terminal_fonts};
    #[cfg(windows)]
    use platform::app_icon;
    #[cfg(target_os = "linux")]
    use platform::linux_prompt;
    #[cfg(target_os = "macos")]
    use platform::macos;
    use terminal::session as terminal_session;
    use windows::{self as desktop_windows, DesktopWindows};

    #[derive(Parser)]
    #[command(about = "Attach to a Corvid multiplexer daemon")]
    struct Options {
        #[arg(long, hide = true, group = "update_startup")]
        update_ready_directory: Option<PathBuf>,
        #[cfg(target_os = "macos")]
        #[arg(long, hide = true, group = "update_startup")]
        window_ready_directory: Option<PathBuf>,
        #[arg(long, hide = true, requires = "update_startup")]
        restore_window: Vec<uuid::Uuid>,
        #[arg(long)]
        state_dir: Option<PathBuf>,
        #[arg(long)]
        daemon: bool,
        #[arg(long)]
        ssh_alias: Option<String>,
        #[cfg(windows)]
        #[arg(long, conflicts_with = "ssh_alias")]
        wsl_distribution: Option<String>,
    }

    let options = Options::parse();
    #[cfg(target_os = "macos")]
    let ready_directory = options
        .window_ready_directory
        .or(options.update_ready_directory);
    #[cfg(not(target_os = "macos"))]
    let ready_directory = options.update_ready_directory;

    #[cfg(target_os = "macos")]
    // No GPUI threads have been started at this point.
    unsafe {
        macos::initialize_environment()
    };
    #[cfg(windows)]
    app_icon::identify()?;
    #[cfg(target_os = "linux")]
    anyhow::ensure!(
        gpui::GraphicalEnvironment::detect()
            .x11_display
            .is_some_and(|display| !display.is_empty()),
        "Corvid Desktop requires an X11 or XWayland display"
    );

    let destination = options
        .ssh_alias
        .map(corvid_client::SshAlias::new)
        .transpose()?
        .map(terminal_session::Destination::Ssh);
    #[cfg(windows)]
    let destination = match options.wsl_distribution {
        Some(name) => Some(terminal_session::Destination::Wsl(
            corvid_client::WslDistribution::new(name)?,
        )),
        None => destination,
    };
    let destination = if destination.is_none() && options.daemon {
        Some(terminal_session::Destination::Local)
    } else {
        destination
    };
    let state = corvid_protocol::paths::state_directory(
        corvid_protocol::paths::StateRole::Desktop,
        options.state_dir,
    )?;
    let preferences_state = state.clone();
    let windows = DesktopWindows::new(state)?;
    let app_windows = windows.clone();

    #[cfg(unix)]
    let (unix_sig_rx, unix_shutdown_done) = {
        let shutdown_done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (sig_tx, sig_rx) = async_channel::bounded::<()>(1);
        let watchdog_done = std::sync::Arc::clone(&shutdown_done);
        let watchdog_plugins = std::sync::Arc::clone(&windows.0.plugin_shutdown);
        if let Err(err) = corvid_async::task::worker("corvid-desktop-signal", move |runtime| {
            let received = runtime.block_on(async {
                let term = corvid_async::signal::signal(corvid_async::signal::UnixSignal::Term);
                let int = corvid_async::signal::signal(corvid_async::signal::UnixSignal::Int);
                corvid_async::select! {
                    res = term => res.is_ok(),
                    res = int => res.is_ok(),
                }
            });
            if received {
                let _ = sig_tx.try_send(());
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
                while std::time::Instant::now() < deadline {
                    if watchdog_done.load(std::sync::atomic::Ordering::Acquire) {
                        return;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                desktop_windows::shutdown_plugins_from_slot(&watchdog_plugins);
                std::process::exit(0);
            }
        }) {
            eprintln!("Could not start Unix signal handler: {err:#}");
        }
        (sig_rx, shutdown_done)
    };

    #[cfg(target_os = "linux")]
    let application = gpui_platform::linux(gpui::WindowingModes::X11);
    #[cfg(not(target_os = "linux"))]
    let application = gpui_platform::application();
    desktop_font::register(&application.text_system())?;
    #[cfg(target_os = "macos")]
    {
        let reopened = windows.clone();
        application.on_reopen(move |cx| {
            if cx.windows().is_empty() {
                reopened.new_window(cx, |error, _| {
                    eprintln!("Could not reopen Corvid: {error:#}");
                });
            }
            cx.activate(true);
        });
    }
    #[cfg(unix)]
    let app_shutdown_done = std::sync::Arc::clone(&unix_shutdown_done);
    application.run(move |cx| {
        #[cfg(target_os = "macos")]
        macos::menus(&app_windows, cx);
        #[cfg(target_os = "linux")]
        cx.set_prompt_builder(linux_prompt::build);
        cx.set_global(appearance::Appearance::load(&preferences_state));
        cx.set_global(command_history::CommandHistory::load(&preferences_state));
        cx.set_global(terminal_fonts::TerminalFonts::load(
            &preferences_state,
            cx.text_system(),
        ));
        let quitting = app_windows.clone();
        cx.on_app_quit(move |cx| {
            let pending = quitting.start_shutdown();
            let timer = cx
                .background_executor()
                .timer(desktop_windows::SHUTDOWN_TIMEOUT);
            #[cfg(unix)]
            let quit_done = std::sync::Arc::clone(&app_shutdown_done);
            async move {
                if !desktop_windows::wait_for_shutdown_or_timeout(pending, timer).await {
                    eprintln!(
                        "Corvid Desktop shutdown timed out after {:?}; exiting anyway",
                        desktop_windows::SHUTDOWN_TIMEOUT
                    );
                }
                #[cfg(unix)]
                quit_done.store(true, std::sync::atomic::Ordering::Release);
            }
        })
        .detach();
        #[cfg(unix)]
        cx.spawn(async move |cx| {
            if unix_sig_rx.recv().await.is_ok() {
                cx.update(|cx| cx.quit());
            }
        })
        .detach();
        app_windows.watch_installed_version(cx);
        app_windows.start_notifications(cx);
        if let Err(error) = app_windows.start_plugin_services(cx) {
            eprintln!("Could not start plugin services: {error:#}");
        }
        app_windows.restore(destination, ready_directory, options.restore_window, cx);
        cx.activate(true);
    });

    let pending = windows.start_shutdown();
    if !pending.is_empty() {
        let _ = corvid_async::task::block_on(corvid_async::time::timeout(
            desktop_windows::SHUTDOWN_TIMEOUT,
            desktop_windows::wait_for_shutdown(pending),
        ))?;
    }
    #[cfg(unix)]
    unix_shutdown_done.store(true, std::sync::atomic::Ordering::Release);
    Ok(std::process::ExitCode::SUCCESS)
}
