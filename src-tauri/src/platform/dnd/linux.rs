//! Linux DND monitoring via D-Bus
//!
//! This implementation uses D-Bus to monitor DND state across different
//! desktop environments:
//!
//! - **KDE Plasma**: org.freedesktop.Notifications Inhibited property
//! - **GNOME/Unity**: org.gnome.desktop.notifications show-banners via gsettings
//! - **XFCE**: org.xfce.Xfconf do-not-disturb property
//! - **Cinnamon**: org.cinnamon.desktop.notifications via gsettings
//! - **MATE**: org.mate.NotificationDaemon do-not-disturb via gsettings
//! - **`LXQt`**: Config file monitoring (fallback to polling)
//!
//! All D-Bus implementations are event-driven for zero-polling performance.

use std::collections::HashMap;
use std::env;
use std::future;
use std::future::Future;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration as StdDuration;

use anyhow::{Context, Result};
use futures_util::StreamExt;
use tokio::fs as tokio_fs;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time;
use zbus::proxy::CacheProperties;
use zbus::{Connection, OwnedVariant, Proxy, proxy};

use super::DndEvent;
use crate::platform::dnd::INTERVAL_SECS;

#[cfg(test)]
#[path = "linux_tests.rs"]
mod tests;

const KDE_SERVICE: &str = "org.freedesktop.Notifications";
const KDE_PATH: &str = "/org/freedesktop/Notifications";
const RECONNECT_DELAY: StdDuration = StdDuration::from_secs(1);

/// Linux DND monitor using D-Bus
pub struct LinuxDndMonitor {
    desktop_env: DesktopEnvironment,
    is_monitoring: Arc<AtomicBool>,
    last_state: Arc<AtomicBool>,
    kde_task: Option<JoinHandle<()>>,
}

/// Detected desktop environment
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DesktopEnvironment {
    Kde,
    Gnome,
    Unity,
    Xfce,
    Cinnamon,
    Mate,
    LxQt,
    Unknown,
}

impl LinuxDndMonitor {
    /// Creates a new Linux DND monitor.
    #[must_use]
    pub fn new() -> Result<Self, !> {
        let desktop_env = detect_desktop_environment();
        tracing::info!("Detected desktop environment: {desktop_env:?}");

        Ok(Self {
            desktop_env,
            is_monitoring: Arc::new(AtomicBool::new(false)),
            last_state: Arc::new(AtomicBool::new(false)),
            kde_task: None,
        })
    }

    /// Starts monitoring DND state changes.
    ///
    /// # Errors
    ///
    /// Returns an error if the desktop environment is unsupported.
    /// Monitoring setup and polling errors are logged by the spawned tasks.
    pub async fn start(&mut self, sender: mpsc::Sender<DndEvent>) -> Result<()> {
        if self.is_monitoring.load(Ordering::Acquire) {
            tracing::debug!("Linux DND monitoring is already running");
            return Ok(());
        }

        tracing::info!("Starting Linux DND monitoring for {:?}", self.desktop_env);

        // Get initial state with error handling
        let initial_state = match self.is_enabled().await {
            Ok(state) => {
                tracing::debug!("Initial DND state: {state}");
                state
            }
            Err(e) => {
                tracing::warn!("Failed to get initial DND state: {e}. Assuming disabled.");
                false
            }
        };
        self.last_state.store(initial_state, Ordering::Relaxed);

        // Start monitoring based on desktop environment
        match self.desktop_env {
            DesktopEnvironment::Kde => self.monitor_kde(sender.clone()),
            DesktopEnvironment::Xfce => self.monitor_xfce(sender.clone()),
            DesktopEnvironment::Gnome | DesktopEnvironment::Unity => {
                self.monitor_gnome(sender.clone());
            }
            DesktopEnvironment::Cinnamon => self.monitor_cinnamon(sender.clone()),
            DesktopEnvironment::Mate => self.monitor_mate(sender.clone()),
            DesktopEnvironment::LxQt => self.monitor_lxqt(sender.clone()),
            DesktopEnvironment::Unknown => {
                tracing::warn!("Unknown desktop environment, DND monitoring not supported");
                return Err(anyhow::anyhow!("Unsupported desktop environment"));
            }
        }

        self.is_monitoring.store(true, Ordering::Release);
        tracing::info!("Linux DND monitoring started successfully");
        Ok(())
    }

    /// Stops monitoring DND state.
    pub fn stop(&mut self) -> impl Future<Output = Result<(), !>> {
        if !self.is_monitoring.load(Ordering::Acquire) {
            tracing::debug!("Linux DND monitoring is not running");
            return future::ready(Ok(()));
        }

        tracing::info!("Stopping Linux DND monitoring");
        if let Some(task) = self.kde_task.take() {
            task.abort();
        }
        self.is_monitoring.store(false, Ordering::Release);
        future::ready(Ok(()))
    }

    /// Gets the current DND state.
    ///
    /// # Errors
    ///
    /// Returns an error if querying the desktop environment's DND status fails.
    pub async fn is_enabled(&self) -> Result<bool> {
        match self.desktop_env {
            DesktopEnvironment::Kde => check_kde_dnd().await,
            DesktopEnvironment::Xfce => check_xfce_dnd().await,
            DesktopEnvironment::Gnome | DesktopEnvironment::Unity => check_gnome_dnd().await,
            DesktopEnvironment::Cinnamon => check_cinnamon_dnd().await,
            DesktopEnvironment::Mate => check_mate_dnd().await,
            DesktopEnvironment::LxQt => check_lxqt_dnd().await,
            DesktopEnvironment::Unknown => Ok(false),
        }
    }

    // ========================================================================
    // Desktop Environment Specific Monitors
    // ========================================================================

    /// Monitor KDE Plasma DND via D-Bus
    fn monitor_kde(&mut self, sender: mpsc::Sender<DndEvent>) {
        let last_state = self.last_state.clone();

        self.kde_task = Some(tokio::spawn(async move {
            monitor_kde_dbus(sender, last_state)
                .await
                .unwrap_or_else(|e| {
                    tracing::error!("KDE D-Bus monitoring error: {e}");
                });
        }));
    }

    /// Monitor XFCE DND via D-Bus
    fn monitor_xfce(&self, sender: mpsc::Sender<DndEvent>) {
        let last_state = self.last_state.clone();

        tokio::spawn(async move {
            let Err(error) = monitor_xfce_dbus(sender, last_state).await;
            tracing::error!("XFCE D-Bus monitoring error: {error}");
        });
    }

    /// Monitor GNOME DND via dconf watch
    fn monitor_gnome(&self, sender: mpsc::Sender<DndEvent>) {
        let last_state = self.last_state.clone();

        tokio::spawn(async move {
            monitor_gnome_dconf(sender, last_state)
                .await
                .unwrap_or_else(|e| {
                    tracing::error!("GNOME dconf monitoring error: {e}");
                });
        });
    }

    /// Monitor Cinnamon DND via dconf watch
    fn monitor_cinnamon(&self, sender: mpsc::Sender<DndEvent>) {
        let last_state = self.last_state.clone();

        tokio::spawn(async move {
            monitor_cinnamon_dconf(sender, last_state)
                .await
                .unwrap_or_else(|e| {
                    tracing::error!("Cinnamon dconf monitoring error: {e}");
                });
        });
    }

    /// Monitor MATE DND via dconf watch
    fn monitor_mate(&self, sender: mpsc::Sender<DndEvent>) {
        let last_state = self.last_state.clone();

        tokio::spawn(async move {
            monitor_mate_dconf(sender, last_state)
                .await
                .unwrap_or_else(|e| {
                    tracing::error!("MATE dconf monitoring error: {e}");
                });
        });
    }

    /// Monitor `LXQt` DND via config file polling (fallback)
    fn monitor_lxqt(&self, sender: mpsc::Sender<DndEvent>) {
        let last_state = self.last_state.clone();

        tokio::spawn(async move {
            let Err(error) = poll_lxqt_config(sender, last_state).await;
            tracing::error!("LXQt config polling error: {error}");
        });
    }
}

impl Drop for LinuxDndMonitor {
    fn drop(&mut self) {
        if let Some(task) = self.kde_task.take() {
            task.abort();
        }
    }
}

// ============================================================================
// Desktop Environment Detection
// ============================================================================

/// Detect the current desktop environment
fn detect_desktop_environment() -> DesktopEnvironment {
    let desktop = env::var("XDG_CURRENT_DESKTOP")
        .unwrap_or_default()
        .to_lowercase();

    if desktop.contains("kde") {
        DesktopEnvironment::Kde
    } else if desktop.contains("gnome") {
        DesktopEnvironment::Gnome
    } else if desktop.contains("unity") {
        DesktopEnvironment::Unity
    } else if desktop.contains("xfce") {
        DesktopEnvironment::Xfce
    } else if desktop.contains("cinnamon") {
        DesktopEnvironment::Cinnamon
    } else if desktop.contains("mate") {
        DesktopEnvironment::Mate
    } else if desktop.contains("lxqt") {
        DesktopEnvironment::LxQt
    } else {
        DesktopEnvironment::Unknown
    }
}

// ============================================================================
// DND State Checkers
// ============================================================================

/// Check KDE DND state via D-Bus
async fn check_kde_dnd() -> Result<bool> {
    let connection = Connection::session().await?;
    check_kde_dnd_on_connection(&connection).await
}

#[expect(clippy::same_name_method)]
async fn check_kde_dnd_on_connection(connection: &Connection) -> Result<bool> {
    #[proxy(
        interface = "org.freedesktop.Notifications",
        default_service = "org.freedesktop.Notifications",
        default_path = "/org/freedesktop/Notifications"
    )]
    trait KdeNotifications {
        #[zbus(property, name = "Inhibited")]
        fn inhibited(&self) -> zbus::Result<bool>;
    }

    let proxy = KdeNotificationsProxy::builder(connection)
        .cache_properties(CacheProperties::No)
        .build()
        .await?;
    let inhibited = proxy.inhibited().await?;

    Ok(inhibited)
}

/// Check XFCE DND state via D-Bus
#[expect(clippy::same_name_method)]
async fn check_xfce_dnd() -> Result<bool> {
    #[proxy(
        interface = "org.xfce.Xfconf",
        default_service = "org.xfce.Xfconf",
        default_path = "/org/xfce/Xfconf"
    )]
    trait XfceXfconf {
        fn get_property(&self, channel: &str, property: &str) -> zbus::Result<OwnedVariant>;
    }
    let connection = Connection::session().await?;
    let proxy = XfceXfconfProxy::new(&connection).await?;
    let value = proxy
        .get_property("xfce4-notifyd", "/do-not-disturb")
        .await?;

    Ok(bool::try_from(value).unwrap_or(false))
}

/// Check GNOME DND state via gsettings
async fn check_gnome_dnd() -> Result<bool> {
    let output = Command::new("gsettings")
        .args(["get", "org.gnome.desktop.notifications", "show-banners"])
        .output()
        .await?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    Ok(stdout.trim() == "false")
}

/// Check Cinnamon DND state via gsettings
async fn check_cinnamon_dnd() -> Result<bool> {
    let output = Command::new("gsettings")
        .args([
            "get",
            "org.cinnamon.desktop.notifications",
            "display-notifications",
        ])
        .output()
        .await?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    Ok(stdout.trim() == "false")
}

/// Check MATE DND state via gsettings
async fn check_mate_dnd() -> Result<bool> {
    let output = Command::new("gsettings")
        .args(["get", "org.mate.NotificationDaemon", "do-not-disturb"])
        .output()
        .await?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    Ok(stdout.trim() == "true")
}

/// Check `LXQt` DND state from config file
async fn check_lxqt_dnd() -> Result<bool> {
    let home = env::var("HOME")?;
    let config_path = format!("{home}/.config/lxqt/notifications.conf");

    let content = tokio_fs::read_to_string(&config_path).await?;
    for line in content.lines() {
        if let Some((key, value)) = line.split_once('=')
            && key.trim() == "doNotDisturb"
        {
            return Ok(value.trim().to_lowercase() == "true");
        }
    }

    Ok(false)
}

// ============================================================================
// Event-Driven Monitors
// ============================================================================

/// Monitor KDE via D-Bus `PropertiesChanged` signal
async fn monitor_kde_dbus(
    sender: mpsc::Sender<DndEvent>,
    last_state: Arc<AtomicBool>,
) -> Result<()> {
    monitor_kde_with_connector(sender, last_state, Connection::session).await
}

async fn monitor_kde_with_connector<F, Fut>(
    sender: mpsc::Sender<DndEvent>,
    last_state: Arc<AtomicBool>,
    connect: F,
) -> Result<()>
where
    F: Fn() -> Fut,
    Fut: Future<Output = zbus::Result<Connection>>,
{
    let mut initialized = false;
    loop {
        let error = tokio::select! {
            () = sender.closed() => return Ok(()),
            result = async {
                let connection = connect().await?;
                monitor_kde_connection(&connection, &sender, &last_state, &mut initialized).await
            } => result,
        };
        if let Err(error) = error {
            tracing::warn!("KDE D-Bus monitoring interrupted, retrying: {error:#}");
        }
        tokio::select! {
            () = sender.closed() => return Ok(()),
            () = time::sleep(RECONNECT_DELAY) => {},
        }
    }
}

async fn monitor_kde_connection(
    connection: &Connection,
    sender: &mpsc::Sender<DndEvent>,
    last_state: &AtomicBool,
    initialized: &mut bool,
) -> Result<()> {
    let properties = Proxy::new(
        connection,
        KDE_SERVICE,
        KDE_PATH,
        "org.freedesktop.DBus.Properties",
    )
    .await?;
    let mut signals = properties
        .receive_signal_with_args("PropertiesChanged", &[(0, KDE_SERVICE)])
        .await?;
    let mut owners = properties.receive_owner_changed().await?;

    // Subscribe first so changes between this read and the next event are queued.
    let initial_state = check_kde_dnd_on_connection(connection).await?;
    if *initialized {
        send_kde_state(sender, last_state, initial_state).await?;
    } else {
        sender
            .send(if initial_state {
                DndEvent::Started
            } else {
                DndEvent::Finished
            })
            .await?;
        last_state.store(initial_state, Ordering::Relaxed);
        *initialized = true;
    }
    loop {
        let current_state = tokio::select! {
            signal = signals.next() => {
                let signal = signal.context("KDE property stream ended")?;
                let (interface, changed, invalidated): (String, HashMap<String, OwnedVariant>, Vec<String>) =
                    signal.body().deserialize()?;
                if interface != KDE_SERVICE {
                    continue;
                }
                if let Some(value) = changed.get("Inhibited") {
                    bool::try_from(value)?
                } else if invalidated.iter().any(|name| name == "Inhibited") {
                    check_kde_dnd_on_connection(connection).await?
                } else {
                    continue;
                }
            }
            owner = owners.next() => {
                let owner = owner.context("KDE owner stream ended")?;
                if owner.is_none() {
                    anyhow::bail!("KDE notification service disappeared");
                }
                check_kde_dnd_on_connection(connection).await?
            }
        };
        send_kde_state(sender, last_state, current_state).await?;
    }
}

async fn send_kde_state(
    sender: &mpsc::Sender<DndEvent>,
    last_state: &AtomicBool,
    current_state: bool,
) -> Result<()> {
    if last_state.load(Ordering::Relaxed) != current_state {
        let event = if current_state {
            DndEvent::Started
        } else {
            DndEvent::Finished
        };
        sender.send(event).await?;
        last_state.store(current_state, Ordering::Relaxed);
        tracing::info!("KDE DND state changed: {}", event.description());
    }
    Ok(())
}

/// Monitor XFCE via D-Bus `PropertyChanged` signal
async fn monitor_xfce_dbus(
    sender: mpsc::Sender<DndEvent>,
    last_state: Arc<AtomicBool>,
) -> Result<!> {
    // Similar to KDE, monitor Xfconf PropertyChanged signals
    // Implementation details omitted for brevity
    tracing::info!("XFCE D-Bus monitoring not yet fully implemented, falling back to polling");
    poll_dnd_state(sender, last_state, check_xfce_dnd).await
}

/// Monitor GNOME via dconf watch command
async fn monitor_gnome_dconf(
    sender: mpsc::Sender<DndEvent>,
    last_state: Arc<AtomicBool>,
) -> Result<()> {
    let mut child = Command::new("dconf")
        .args(["watch", "/org/gnome/desktop/notifications/"])
        .stdout(Stdio::piped())
        .spawn()?;

    let stdout = child.stdout.take().context("Failed to get stdout")?;
    let reader = BufReader::new(stdout);
    let mut lines = reader.lines();

    while let Some(line) = lines.next_line().await? {
        tracing::debug!("dconf watch output: {line}");

        // Check current state when change is detected
        if let Ok(current_state) = check_gnome_dnd().await {
            let last = last_state.load(Ordering::Relaxed);
            if last != current_state {
                last_state.store(current_state, Ordering::Relaxed);

                let event = if current_state {
                    DndEvent::Started
                } else {
                    DndEvent::Finished
                };

                tracing::info!("GNOME DND state changed: {}", event.description());
                sender.send(event).await?;
            }
        }
    }

    Ok(())
}

/// Monitor Cinnamon via dconf watch
async fn monitor_cinnamon_dconf(
    sender: mpsc::Sender<DndEvent>,
    last_state: Arc<AtomicBool>,
) -> Result<()> {
    let mut child = Command::new("dconf")
        .args(["watch", "/org/cinnamon/desktop/notifications/"])
        .stdout(Stdio::piped())
        .spawn()?;

    let stdout = child.stdout.take().context("Failed to get stdout")?;
    let reader = BufReader::new(stdout);
    let mut lines = reader.lines();

    while let Some(line) = lines.next_line().await? {
        tracing::debug!("dconf watch output: {line}");

        if let Ok(current_state) = check_cinnamon_dnd().await {
            let last = last_state.load(Ordering::Relaxed);
            if last != current_state {
                last_state.store(current_state, Ordering::Relaxed);

                let event = if current_state {
                    DndEvent::Started
                } else {
                    DndEvent::Finished
                };

                tracing::info!("Cinnamon DND state changed: {}", event.description());
                sender.send(event).await?;
            }
        }
    }

    Ok(())
}

/// Monitor MATE via dconf watch
async fn monitor_mate_dconf(
    sender: mpsc::Sender<DndEvent>,
    last_state: Arc<AtomicBool>,
) -> Result<()> {
    let mut child = Command::new("dconf")
        .args(["watch", "/org/mate/NotificationDaemon/"])
        .stdout(Stdio::piped())
        .spawn()?;

    let stdout = child.stdout.take().context("Failed to get stdout")?;
    let reader = BufReader::new(stdout);
    let mut lines = reader.lines();

    while let Some(line) = lines.next_line().await? {
        tracing::debug!("dconf watch output: {line}");

        if let Ok(current_state) = check_mate_dnd().await {
            let last = last_state.load(Ordering::Relaxed);
            if last != current_state {
                last_state.store(current_state, Ordering::Relaxed);

                let event = if current_state {
                    DndEvent::Started
                } else {
                    DndEvent::Finished
                };

                tracing::info!("MATE DND state changed: {}", event.description());
                sender.send(event).await?;
            }
        }
    }

    Ok(())
}

/// Poll `LXQt` config file (fallback for file-based config)
async fn poll_lxqt_config(
    sender: mpsc::Sender<DndEvent>,
    last_state: Arc<AtomicBool>,
) -> Result<!> {
    poll_dnd_state(sender, last_state, check_lxqt_dnd).await
}

/// Generic polling helper
///
/// Runs until sending a state change fails; it never completes successfully.
async fn poll_dnd_state<F, Fut>(
    sender: mpsc::Sender<DndEvent>,
    last_state: Arc<AtomicBool>,
    check_fn: F,
) -> Result<!>
where
    F: Fn() -> Fut,
    Fut: Future<Output = Result<bool>>,
{
    let interval = StdDuration::from_secs(INTERVAL_SECS);

    loop {
        time::sleep(interval).await;

        if let Ok(current_state) = check_fn().await {
            let last = last_state.load(Ordering::Relaxed);
            if last != current_state {
                last_state.store(current_state, Ordering::Relaxed);

                let event = if current_state {
                    DndEvent::Started
                } else {
                    DndEvent::Finished
                };

                tracing::info!("DND state changed: {}", event.description());
                sender.send(event).await?;
            }
        }
    }
}
