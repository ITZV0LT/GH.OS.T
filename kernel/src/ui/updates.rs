//! Update prompts: the check at startup, "Check now" in Settings > Update, and the
//! download/verify/install flow with a progress dialog.

use super::{Desktop, Notice};
use crate::apps::{Action, Level};
use crate::settings;
use crate::update::{self, Release};
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

/// Give up on the startup check if the network isn't up this long after boot.
const BOOT_CHECK_DEADLINE_MS: u64 = 60_000;

impl Desktop {
    fn show_busy(&mut self, title: &str, body: &str) {
        self.modal = Some(Notice { title: title.into(), body: body.into(), level: Level::Info, born: 0, buttons: Vec::new(), check: None, input: None, then: None });
        self.dirty = true;
        self.render();
    }

    /// Startup check, run from `tick` once the network is up.
    pub(super) fn update_tick(&mut self) {
        if self.update_boot_done || !settings::on("auto_update") {
            return;
        }
        let now = crate::time::uptime_ms();
        if now > BOOT_CHECK_DEADLINE_MS {
            self.update_boot_done = true;
            return;
        }
        // wait until the desktop has settled and DHCP is done, and nothing modal is open
        if now < 4000 || !crate::net::online() || self.modal.is_some() {
            return;
        }
        self.update_boot_done = true;
        self.check_updates(false);
    }

    pub(super) fn check_updates(&mut self, manual: bool) {
        if manual {
            self.show_busy("Checking for updates", "Contacting the GH.OS.T update server...");
        }
        let r = update::check();
        if manual {
            self.modal = None;
        }
        *update::LAST_CHECK.lock() = Some((crate::time::uptime_ms(), match &r {
            Ok(Some(rel)) => format!("Version {} is available", rel.version),
            Ok(None) => String::from("GH.OS.T is up to date"),
            Err(e) => format!("Couldn't check: {e}"),
        }));
        match r {
            Ok(Some(rel)) => self.offer_update(rel),
            Ok(None) if manual => self.sys.notify("You're up to date", &format!("GH.OS.T {} is the newest version.", crate::VERSION), Level::Success),
            Ok(None) => {}
            Err(e) if manual => self.sys.notify("Couldn't check for updates", &e, Level::Warning),
            Err(e) => crate::klog!("update: startup check failed: {e}"),
        }
        self.dirty = true;
    }

    fn offer_update(&mut self, rel: Release) {
        let notes = if rel.notes.is_empty() { String::new() } else { format!("{}\n\n", rel.notes) };
        let body = format!(
            "GH.OS.T {} is available (you have {}). {}It's {} and signed by the GH.OS.T release key; the signature is checked before anything is installed.",
            rel.version,
            crate::VERSION,
            notes,
            crate::fs::human_size(rel.size as u64)
        );
        self.update_found = Some(rel);
        self.modal = Some(Notice {
            title: "Update available".into(),
            body,
            level: Level::Info,
            born: 0,
            buttons: alloc::vec![("Download and install".into(), Action::InstallUpdate), ("Later".into(), Action::Nothing)],
            check: None,
            input: None,
            then: None,
        });
        self.dirty = true;
    }

    pub(super) fn install_update(&mut self) {
        let Some(rel) = self.update_found.clone() else { return };
        if let Err(e) = update::boot_volume_mount() {
            return self.sys.notify("Can't install the update", &e, Level::Warning);
        }
        self.show_busy(&format!("Downloading GH.OS.T {}", rel.version), "Keep the computer on and connected.");
        let mut last = 0u64;
        let r = update::download(&rel, &mut |got, total| {
            let now = crate::time::uptime_ms();
            if now - last < 120 {
                return;
            }
            last = now;
            self.progress = Some((got, total.or(Some(rel.size))));
            self.dirty = true;
            self.render();
        });
        self.progress = None;
        let bin = match r {
            Ok(b) => b,
            Err(e) => {
                self.modal = None;
                return self.sys.notify("Update failed", &e, Level::Danger);
            }
        };
        self.show_busy("Installing update", "Signature verified. Writing the new system files...");
        let r = update::install(&mut self.sys.vfs, &bin);
        self.modal = None;
        match r {
            Ok(()) => {
                self.update_found = None;
                self.modal = Some(Notice {
                    title: "Update installed".into(),
                    body: format!("GH.OS.T {} starts the next time you restart. The previous version is kept as a backup.", rel.version),
                    level: Level::Success,
                    born: 0,
                    buttons: alloc::vec![("Restart now".into(), Action::Reboot), ("Later".into(), Action::Nothing)],
                    check: None,
                    input: None,
                    then: None,
                });
            }
            Err(e) => self.sys.notify("Update failed", &e, Level::Danger),
        }
        self.dirty = true;
    }
}
