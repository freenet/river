//! The screen a Windows `river.exe` shows when it is run from somewhere other than its install
//! folder: "Install River for this user", with a way to run without installing.
//!
//! River's own window shows it (the shell starts a small window of its own for it, before the
//! app proper), so it looks like the rest of River and renders as a scene. The shell supplies a
//! [`SelfInstallHost`] that does the copying and the registering; nothing here touches the disk.

use std::sync::Arc;

use rune::AppHandle;

use crate::RiverApp;

/// What running this copy would do to what is already installed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Kind {
    /// River is not installed for this user.
    Fresh,
    /// This copy is newer than the installed River `installed`.
    Update { installed: String },
    /// The same version is installed.
    Reinstall,
    /// This copy is older than the installed River `installed`.
    Older { installed: String },
}

impl Kind {
    pub fn title(&self) -> &'static str {
        match self {
            Kind::Fresh => "Install River for this user",
            Kind::Update { .. } => "Update River",
            Kind::Reinstall => "Reinstall River",
            Kind::Older { .. } => "Replace River with an older version",
        }
    }

    pub fn button(&self) -> &'static str {
        match self {
            Kind::Fresh => "Install",
            Kind::Update { .. } => "Update",
            Kind::Reinstall => "Reinstall",
            Kind::Older { .. } => "Install the older version",
        }
    }

    /// The words under the title. `version` is this copy's.
    pub fn body(&self, version: &str) -> String {
        match self {
            Kind::Fresh => format!(
                "River {version} will be put in your user folder, with a Start menu shortcut \
                 and an entry in Apps & features. It needs no administrator rights. Your rooms \
                 and settings are not touched."
            ),
            Kind::Update { installed } => format!(
                "River {installed} is installed. This is River {version}. Updating replaces \
                 the installed program; your rooms and settings stay as they are."
            ),
            Kind::Reinstall => format!(
                "River {version} is already installed. Reinstalling puts this copy in its \
                 place and repairs the shortcut and the Apps & features entry."
            ),
            Kind::Older { installed } => format!(
                "River {installed} is installed, and this is the older River {version}. \
                 Installing it replaces the newer one."
            ),
        }
    }
}

/// How an install that worked ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Installed {
    /// The installed River was started: this window is done.
    Started,
    /// A River was already running, so the installed one was not started (it would only show
    /// the running one). The window says so and stays until closed.
    StillRunning,
}

/// What the shell does for the screen.
pub trait SelfInstallHost: Send + Sync + 'static {
    /// Copy this program into place, register it, and start the installed copy. Blocking: the
    /// screen calls it on a worker thread. The error is in words for the person.
    fn install(&self) -> Result<Installed, String>;

    /// "Run without installing": start this copy as it is, without the offer, and remember the
    /// choice. The screen quits afterwards.
    fn run_here(&self);
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Stage {
    Offer,
    Working,
    /// Installed, but a River was running and was left alone. The words say what to do.
    Done(String),
    Failed(String),
}

pub struct SelfInstall {
    pub kind: Kind,
    /// This copy's version.
    pub version: String,
    pub stage: Stage,
    host: Option<Arc<dyn SelfInstallHost>>,
    handle: Option<AppHandle<RiverApp>>,
}

/// What the window says when it installed but left a running River alone.
pub const STILL_RUNNING: &str = "River was installed. A River is already running, so it was not \
restarted: quit it from its tray icon (right-click it, then Quit River), then start River from the \
Start menu.";

impl SelfInstall {
    /// For a scene or a test: nothing is installed by pressing its buttons.
    pub fn preview(kind: Kind, version: &str, stage: Stage) -> Self {
        SelfInstall {
            kind,
            version: version.to_owned(),
            stage,
            host: None,
            handle: None,
        }
    }

    pub fn live(
        kind: Kind,
        version: &str,
        host: Arc<dyn SelfInstallHost>,
        handle: AppHandle<RiverApp>,
    ) -> Self {
        SelfInstall {
            host: Some(host),
            handle: Some(handle),
            ..SelfInstall::preview(kind, version, Stage::Offer)
        }
    }

    /// Start the install on a worker thread.
    pub fn start(&mut self) {
        if self.stage == Stage::Working {
            return;
        }
        let (Some(host), Some(handle)) = (self.host.clone(), self.handle.clone()) else {
            return;
        };
        self.stage = Stage::Working;
        std::thread::spawn(move || {
            let result = host.install();
            handle.update(move |s, tx| match (&mut s.self_install, result) {
                (_, Ok(Installed::Started)) => tx.quit(),
                (Some(i), Ok(Installed::StillRunning)) => {
                    i.stage = Stage::Done(STILL_RUNNING.into())
                }
                (Some(i), Err(words)) => i.stage = Stage::Failed(words),
                (None, _) => {}
            });
        });
    }

    /// Run this copy without installing, and leave.
    pub fn run_here(&mut self, tx: &mut rune::Tx) {
        if let Some(host) = &self.host {
            host.run_here();
            tx.quit();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_kind_says_what_it_will_do() {
        let fresh = Kind::Fresh;
        assert_eq!(fresh.title(), "Install River for this user");
        assert_eq!(fresh.button(), "Install");
        assert!(fresh.body("0.1.4").contains("River 0.1.4"));
        assert!(fresh.body("0.1.4").contains("administrator"));
        let up = Kind::Update {
            installed: "0.1.3".into(),
        };
        assert_eq!(up.button(), "Update");
        let body = up.body("0.1.4");
        assert!(body.contains("0.1.3") && body.contains("0.1.4"), "{body}");
        let old = Kind::Older {
            installed: "0.2.0".into(),
        };
        assert!(old.body("0.1.4").contains("older"));
        assert_eq!(Kind::Reinstall.button(), "Reinstall");
    }

    #[test]
    fn a_preview_has_no_host_to_run() {
        let mut i = SelfInstall::preview(Kind::Fresh, "0.1.4", Stage::Offer);
        i.start();
        assert_eq!(i.stage, Stage::Offer, "nothing to run, so nothing starts");
    }
}
