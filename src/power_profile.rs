//! The system power profile, from power-profiles-daemon on the system bus.
//!
//! While the profile is "power-saver" the desktop turns the compositor's blur off to save
//! battery, and a see-through sidebar without blur behind it reads badly, so TJ draws it opaque
//! until the profile changes back (see `Settings::draws_transparent`). The saved settings are
//! left alone. Without the daemon TJ behaves as if the profile were never power-saver.

use gpui_kit::App;
use smol::stream::StreamExt;

/// Whether the system is in power-saver right now; absent until the daemon first answers.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PowerSaver(pub bool);

impl gpui_kit::Global for PowerSaver {}

/// The daemon's bus names, newest first; each name is also its object's interface. Daemons
/// before 0.20 only have the second.
const SOURCES: [(&str, &str); 2] = [
    ("org.freedesktop.UPower.PowerProfiles", "/org/freedesktop/UPower/PowerProfiles"),
    ("net.hadess.PowerProfiles", "/net/hadess/PowerProfiles"),
];

const PROPERTY: &str = "ActiveProfile";

/// Whether `profile` (the daemon's `ActiveProfile`) is the power-saver one.
pub fn is_power_saver(profile: &str) -> bool {
    profile == "power-saver"
}

/// Whether the system is in power-saver, as last reported.
pub fn power_saver(cx: &App) -> bool {
    cx.try_global::<PowerSaver>().is_some_and(|p| p.0)
}

/// Follow the active profile in the background and redraw the windows when power-saver starts
/// or ends.
pub fn watch(cx: &mut App) {
    let (tx, rx) = smol::channel::unbounded::<bool>();
    // The bus is read off the UI thread; a missing bus or daemon just ends the task quietly.
    cx.background_executor()
        .spawn(async move {
            let _ = follow(tx).await;
        })
        .detach();
    cx.spawn(async move |cx| {
        while let Ok(on) = rx.recv().await {
            cx.update(|cx| {
                if power_saver(cx) != on {
                    cx.set_global(PowerSaver(on));
                    cx.refresh_windows();
                }
            });
        }
    })
    .detach();
}

/// Send whether the profile is power-saver now and on every change, from the first daemon name
/// that answers.
async fn follow(tx: smol::channel::Sender<bool>) -> zbus::Result<()> {
    let bus = zbus::Connection::system().await?;
    for (name, path) in SOURCES {
        let proxy = zbus::Proxy::new(&bus, name, path, name).await?;
        // Not there under this name (or not at all): try the next.
        let Ok(profile) = proxy.get_property::<String>(PROPERTY).await else { continue };
        if tx.send(is_power_saver(&profile)).await.is_err() {
            return Ok(());
        }
        // Yields the current value first, then each change.
        let mut changes = proxy.receive_property_changed::<String>(PROPERTY).await;
        while let Some(change) = changes.next().await {
            let Ok(profile) = change.get().await else { continue };
            if tx.send(is_power_saver(&profile)).await.is_err() {
                break;
            }
        }
        break;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::is_power_saver;

    #[test]
    fn only_the_power_saver_profile_counts() {
        assert!(is_power_saver("power-saver"));
        assert!(!is_power_saver("balanced"));
        assert!(!is_power_saver("performance"));
        assert!(!is_power_saver(""), "an unreadable profile leaves the sidebar alone");
    }
}
