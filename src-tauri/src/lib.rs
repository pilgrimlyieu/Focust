//! # Focust - A Cross-Platform Break Reminder Application
//!
//! Focust is a Tauri-based application that helps users take regular breaks
//! with customizable schedules and themes. This crate provides the Rust backend
//! for the application.
//!
//! ## Architecture
//!
//! - **`cmd`**: Tauri command handlers for IPC communication
//! - **`config`**: Configuration management and persistence
//! - **`core`**: Core business logic (audio, scheduling, themes, suggestions)
//! - **`monitors`**: Environment monitoring (idle detection, DND, app exclusions)
//! - **`platform`**: Platform-specific integrations (tray, hotkeys, notifications)
//! - **`scheduler`**: Event-driven break scheduling system
//! - **`utils`**: Utility functions (logging, error handling)

use tauri::Manager;
use tauri::async_runtime::spawn as tauri_spawn;
use tauri_plugin_autostart::ManagerExt;

use crate::{
    cmd::{SchedulerCmd, ShutdownTx},
    core::payload::PromptPayloadStore,
    scheduler::manager::SchedulerManager,
};

pub mod cmd;
pub mod config;
pub mod core;
pub mod monitors;
pub mod platform;
pub mod scheduler;
pub mod utils;

/// Runs the Tauri application with all plugins and setup logic.
///
/// # Panics
///
/// Panics if:
/// - Retrieving the app log directory fails (wrapped in `expect`)
/// - The Tauri application fails to build (wrapped in `expect`)
///
/// These are intentional as the application cannot function without valid paths and a Tauri runtime.
#[expect(clippy::too_many_lines, clippy::expect_used, clippy::print_stderr)]
#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // Keep the native registration alive in the event-loop closure.
    // The macOS observer is not Send + Sync, so it cannot be stored with
    // app.manage() or moved into the background monitor task.
    let mut wake_monitor = None;
    tauri::Builder::default()
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            // When a second instance is launched, focus the existing settings window
            tracing::info!("Single instance: attempting to focus existing window");

            app.get_webview_window("settings").map_or_else(
                || {
                    tracing::warn!("Settings window not found, creating new one");
                    platform::create_settings_window(app).unwrap_or_else(|e| {
                        tracing::error!("Failed to create settings window: {e}");
                    });
                },
                |window| {
                    window.show().unwrap_or_else(|e| {
                        tracing::error!("Failed to show settings window: {e}");
                    });
                    window.set_focus().unwrap_or_else(|e| {
                        tracing::error!("Failed to focus settings window: {e}");
                    });
                    window.unminimize().unwrap_or_else(|e| {
                        tracing::error!("Failed to unminimize settings window: {e}");
                    });
                },
            );
        }))
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            Some(vec!["--minimized"]),
        ))
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_global_shortcut::Builder::new().build())
        .plugin(tauri_plugin_notification::init())
        .setup(|app| {
            #[cfg(target_os = "macos")]
            app.set_activation_policy(tauri::ActivationPolicy::Accessory);

            let log_dir =
                utils::get_app_log_dir(app.handle()).expect("Failed to get app log directory");

            let handle = app.handle().clone();

            tauri_spawn(async move {
                // Load app config first to get log level
                let app_config = config::load_config(&handle).await;

                // Initialize logging with configured level
                utils::init_logging(&log_dir, app_config.advanced.log_level).unwrap_or_else(|e| {
                    eprintln!("Failed to initialize logging: {e}");
                });

                tracing::info!(
                    "Logging initialized with level: {}",
                    app_config.advanced.log_level
                );

                // Initialize audio player
                match core::audio::init_audio_player() {
                    Ok(player_state) => {
                        handle.manage(player_state);
                        tracing::info!("Audio player initialized and managed by Tauri");
                    }
                    Err(e) => {
                        tracing::error!("Failed to initialize audio player: {e}");
                    }
                }

                // Initialize prompt payload store
                handle.manage(PromptPayloadStore::new());

                let shared_config = config::SharedConfig::new(app_config.clone());
                handle.manage(shared_config);

                // Sync system autostart with config preference
                if app_config.autostart
                    && let Err(e) = handle.autolaunch().enable()
                {
                    tracing::warn!("Failed to enable autostart on startup: {e}");
                }

                // Setup system tray after config is loaded
                platform::setup_tray(&handle).await.unwrap_or_else(|e| {
                    tracing::error!("Failed to setup system tray: {e}");
                });

                // Register global shortcuts (after config is managed)
                platform::register_shortcuts(&handle)
                    .await
                    .unwrap_or_else(|e| {
                        tracing::error!("Failed to register shortcuts: {e}");
                    });

                // Load suggestions
                let suggestions_config = core::suggestions::load_suggestions(&handle).await;
                let shared_suggestions =
                    core::suggestions::SharedSuggestions::new(suggestions_config);
                handle.manage(shared_suggestions);

                let (cmd_tx, shutdown_tx, shared_state) = SchedulerManager::init(&handle);

                // Register shared state for Tauri commands to access
                handle.manage(shared_state.clone());

                // Spawn monitors based on configuration
                let mut monitors: Vec<Box<dyn monitors::Monitor>> = vec![];

                // Always add idle monitor (it will self-disable if detection fails)
                tracing::info!(
                    "Idle monitoring enabled (threshold: {}s)",
                    app_config.inactive_s
                );
                monitors.push(Box::new(monitors::IdleMonitor::new(app_config.inactive_s)));

                // Add DND monitor if enabled
                if app_config.monitor_dnd {
                    tracing::info!("DND monitoring enabled");
                    let dnd_monitor = monitors::DndMonitor::new();
                    monitors.push(Box::new(dnd_monitor));
                } else {
                    tracing::info!("DND monitoring disabled");
                }

                // Add app whitelist monitor if there are exclusion rules
                if !app_config.app_exclusions.is_empty() {
                    let active_count = app_config
                        .app_exclusions
                        .iter()
                        .filter(|e| e.active)
                        .count();

                    match monitors::AppWhitelistMonitor::new(app_config.app_exclusions.clone()) {
                        Ok(monitor) => {
                            tracing::info!(
                                "App whitelist monitoring enabled ({active_count} active rule(s))"
                            );
                            monitors.push(Box::new(monitor));
                        }
                        Err(err) => {
                            tracing::warn!("Failed to initialize app whitelist monitor: {err}");
                        }
                    }
                }

                if monitors.is_empty() {
                    tracing::info!("No monitors enabled");
                } else {
                    monitors::spawn_monitor_tasks(
                        monitors,
                        cmd_tx.clone(),
                        handle.clone(),
                        shared_state.clone(),
                    );
                }

                handle.manage(SchedulerCmd(cmd_tx)); // keep alive
                handle.manage(ShutdownTx(shutdown_tx));
            });

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            cmd::audio::play_audio,
            cmd::audio::play_builtin_audio,
            cmd::audio::stop_audio,
            cmd::autostart::is_autostart_enabled,
            cmd::autostart::set_autostart_enabled,
            cmd::config::get_config,
            cmd::config::pick_background_image,
            cmd::config::save_config,
            cmd::payload::get_prompt_payload,
            cmd::payload::remove_prompt_payload,
            cmd::payload::store_prompt_payload,
            cmd::scheduler::prompt_finished,
            cmd::scheduler::pause_scheduler,
            cmd::scheduler::postpone_break,
            cmd::scheduler::request_break_status,
            cmd::scheduler::resume_scheduler,
            cmd::scheduler::skip_break,
            cmd::scheduler::trigger_event,
            cmd::suggestions::get_suggestions,
            cmd::suggestions::save_suggestions,
            cmd::system::exit_application,
            cmd::system::is_windows_portable,
            cmd::system::open_config_directory,
            cmd::system::open_log_directory,
            cmd::system::restart_application,
            cmd::window::close_all_prompt_windows,
        ])
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(move |app_handle, event| {
            match &event {
                tauri::RunEvent::Ready => match platform::wake::WakeMonitor::new(app_handle) {
                    Ok(monitor) => wake_monitor = Some(monitor),
                    Err(error) => {
                        tracing::warn!("System wake notifications unavailable: {error:#}");
                    }
                },
                // Clean up on actual exit; ExitRequested may be prevented below.
                tauri::RunEvent::Exit => drop(wake_monitor.take()),
                // Prevent exit when all window destroyed
                // See: https://github.com/tauri-apps/tauri/issues/13511
                tauri::RunEvent::ExitRequested { api, code, .. } => {
                    if code.is_none() {
                        api.prevent_exit();
                    } else {
                        tracing::info!("Application exit code: {code:?}");
                    }
                }
                _ => {}
            }
        });
}
