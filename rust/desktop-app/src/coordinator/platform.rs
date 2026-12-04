use crate::{
    diagnostic_log::DiagnosticLog,
    events::{AppEvent, EventSender},
    scanner_helper::scan_entry_games,
};
use emusync_application::library::game_specific_targets;
use emusync_application::library::{EntryEditResult, SteamRegistration};
use emusync_data_local::{ConfigManager, LocalSaveTargets};
use emusync_domain::{
    execution::{BrowserLauncher, PathPicker, PickerType},
    library::{GameEntry, SaveTarget, SaveTargetAccess, SaveTargetType, SteamLibrary},
};
use emusync_platform_desktop::{DesktopBrowserLauncher, DesktopSteamLibrary};
use emusync_presentation::i18n::{Language, Texts, fill, texts};
use emusync_presentation::model::{AppStatus, GameItem, PathTarget, PickMode};
use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};
use tokio::runtime::Handle;

/// How long opening the log waits for the records still on their way to it.
const LOG_OPEN_FLUSH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);

#[derive(Clone)]
pub struct PlatformServices {
    pub config_manager: ConfigManager,
    pub steam: DesktopSteamLibrary,
    pub browser: Arc<DesktopBrowserLauncher>,
    pub picker: Arc<dyn PathPicker<Error = std::io::Error> + Send + Sync>,
    pub event_tx: EventSender,
    pub redraw: Arc<dyn Fn() + Send + Sync>,
    pub tokio_handle: Handle,
    pub scan_revision: Arc<AtomicU64>,
    pub steam_revision: Arc<AtomicU64>,
    /// The interface language, for the messages these services send.
    pub language: crate::CurrentLanguage,
    /// Where errors and the operations around them are recorded.
    pub log: DiagnosticLog,
}

impl PlatformServices {
    /// Records `message` in English under `topic` and shows it as a toast in the
    /// interface language, saying the log has the details.
    pub fn log_error_toast(&self, topic: &'static str, message: impl Fn(&'static Texts) -> String) {
        self.log.error(topic, message(texts(Language::English)));
        self.toast_logged_error(message);
    }

    /// Shows an error toast that says the log has the details, without recording it:
    /// for errors already recorded with more detail than the toast gives.
    pub fn toast_logged_error(&self, message: impl Fn(&'static Texts) -> String) {
        let t = self.language.texts();
        let _ = self.event_tx.send(AppEvent::Toast(fill(
            t.msg_error_with_log_hint,
            &[("message", &message(t))],
        )));
    }

    /// Records `message` in English under `topic` and shows it in the error dialog in
    /// the interface language.
    pub fn log_error_status(
        &self,
        topic: &'static str,
        message: impl Fn(&'static Texts) -> String,
    ) {
        self.log.error(topic, message(texts(Language::English)));
        let _ = self
            .event_tx
            .send(AppEvent::StatusChanged(AppStatus::Error {
                message: message(self.language.texts()),
            }));
    }

    pub fn toggle_steam(&self, entry: GameEntry) {
        let name = entry.common().name.clone();
        let is_registered = self.is_registered_in_steam(&entry);

        let reg = SteamRegistration::new(self.config_manager.clone(), self.steam.clone());
        let result = if is_registered {
            reg.unregister(&entry)
        } else {
            reg.register(&entry)
        };

        match result {
            Ok(EntryEditResult { config, .. }) => {
                let _ = self.event_tx.send(AppEvent::ConfigReloaded(config));
                let _ = self.event_tx.send(AppEvent::SteamRegistrationUpdated {
                    entry_name: name.clone(),
                    registered: !is_registered,
                });
                let t = self.language.texts();
                let msg = if !is_registered {
                    fill(t.msg_steam_added, &[("name", &name)])
                } else {
                    fill(t.msg_steam_removed, &[("name", &name)])
                };
                let _ = self.event_tx.send(AppEvent::Toast(msg));
                (self.redraw)();
            }
            Err(err) => {
                self.log_error_toast("steam", |t| fill(t.msg_steam_failed, &[("error", &err)]));
            }
        }
    }

    pub fn pick_path(
        &self,
        request_id: u64,
        target: PathTarget,
        mode: PickMode,
        initial_path: String,
    ) -> tokio::task::JoinHandle<()> {
        let picker = self.picker.clone();
        let tx = self.event_tx.clone();
        let redraw = self.redraw.clone();
        let services = self.clone();

        let kind = match mode {
            PickMode::File => PickerType::File,
            PickMode::Directory => PickerType::Directory,
        };

        let t = self.language.texts();
        self.tokio_handle.spawn_blocking(move || {
            match picker.pick(t.select_path, &initial_path, kind) {
                Ok(Some(path)) => {
                    let _ = tx.send(AppEvent::PathPicked {
                        request_id,
                        target,
                        mode,
                        path,
                    });
                    (redraw)();
                }
                Ok(None) => {}
                Err(err) => {
                    services.log_error_toast("file chooser", |t| {
                        fill(t.msg_file_chooser_failed, &[("error", &err)])
                    });
                }
            }
        })
    }

    /// Reads the game's own save targets off the UI thread, then opens its dialog.
    pub fn load_game_edit(&self, item: GameItem) -> tokio::task::JoinHandle<()> {
        let services = self.clone();
        self.tokio_handle.spawn_blocking(move || {
            let rom_name = item.rom_file_name();
            match game_specific_targets(&LocalSaveTargets, &item.entry, rom_name.as_deref()) {
                Ok(targets) => {
                    let _ = services.event_tx.send(AppEvent::GameEditReady {
                        item: Box::new(item),
                        targets,
                    });
                }
                Err(err) => services.log_error_toast("library", |t| {
                    fill(t.msg_save_paths_unreadable, &[("error", &err)])
                }),
            }
        })
    }

    /// Resolves restore paths off the UI thread with `for_restore`, which rejects names
    /// escaping the destination.
    pub fn preview_restore_paths(
        &self,
        request_id: u64,
        destination: String,
        names: Vec<String>,
    ) -> tokio::task::JoinHandle<()> {
        let tx = self.event_tx.clone();
        let redraw = self.redraw.clone();
        self.tokio_handle.spawn_blocking(move || {
            let paths = restore_targets(&destination, false, &names)
                .map(|targets| dedup_paths(&targets))
                .unwrap_or_default();
            let _ = tx.send(AppEvent::RestorePathsPreviewed {
                request_id,
                destination,
                paths,
            });
            (redraw)();
        })
    }

    /// Reports the real kind of a typed save path, if it exists.
    pub fn detect_save_target_type(
        &self,
        index: usize,
        path: String,
    ) -> tokio::task::JoinHandle<()> {
        let tx = self.event_tx.clone();
        let redraw = self.redraw.clone();
        self.tokio_handle.spawn_blocking(move || {
            if let Ok(Some(kind)) = LocalSaveTargets.type_of(path.trim()) {
                let _ = tx.send(AppEvent::SaveTargetTypeDetected { index, path, kind });
                (redraw)();
            }
        })
    }

    pub fn open_config_dir(&self) {
        let config_path = self.config_manager.path();
        let dir = config_path.parent().unwrap_or_else(|| Path::new("."));
        if let Err(err) = self.browser.open(&dir.to_string_lossy()) {
            self.log_error_toast("files", |t| {
                fill(t.msg_open_folder_failed, &[("error", &err)])
            });
        }
    }

    /// Opens the diagnostic log in the system's viewer, once every record so far is in it.
    pub fn open_log(&self) -> tokio::task::JoinHandle<()> {
        let services = self.clone();
        self.tokio_handle.spawn_blocking(move || {
            let Some(log_path) = services.log.path() else {
                // No pointer to the log: there is none to open.
                let _ = services.event_tx.send(AppEvent::Toast(
                    services.language.texts().msg_log_unavailable.to_owned(),
                ));
                return;
            };
            services.log.flush(LOG_OPEN_FLUSH_TIMEOUT);
            if let Err(err) = services.browser.open(&log_path.to_string_lossy()) {
                services
                    .log_error_toast("files", |t| fill(t.msg_open_log_failed, &[("error", &err)]));
            }
        })
    }

    /// Whether `entry` has a Steam shortcut. When the shortcuts cannot be read, the
    /// configuration's record of it answers, and the reason is logged.
    pub fn is_registered_in_steam(&self, entry: &GameEntry) -> bool {
        self.steam.is_registered(entry).unwrap_or_else(|err| {
            self.log.error(
                "steam",
                format_args!(
                    "could not read the Steam shortcut of '{}': {err}",
                    entry.common().name
                ),
            );
            entry.common().steam_app_id.is_some()
        })
    }

    pub fn scan_entry_games_async(&self, entry: GameEntry) -> (u64, tokio::task::JoinHandle<()>) {
        let revision = self.scan_revision.fetch_add(1, Ordering::SeqCst) + 1;
        let tx = self.event_tx.clone();
        let redraw = self.redraw.clone();
        let entry_name = entry.common().name.clone();

        let handle = self.tokio_handle.spawn_blocking(move || {
            let games = scan_entry_games(&entry);
            let _ = tx.send(AppEvent::EntryGamesScanned {
                entry_name,
                games,
                revision,
            });
            (redraw)();
        });

        (revision, handle)
    }

    /// Re-reads Steam availability and registrations off the UI thread.
    pub fn refresh_steam_state_async(
        &self,
        entries: Vec<GameEntry>,
    ) -> tokio::task::JoinHandle<()> {
        let revision = self.steam_revision.fetch_add(1, Ordering::SeqCst) + 1;
        let steam = self.steam.clone();
        let tx = self.event_tx.clone();
        let redraw = self.redraw.clone();

        self.tokio_handle.spawn_blocking(move || {
            let available = steam.is_available().unwrap_or(false);
            let registered = entries
                .iter()
                .filter(|entry| {
                    steam
                        .is_registered(entry)
                        .unwrap_or(entry.common().steam_app_id.is_some())
                })
                .map(|entry| entry.common().name.clone())
                .collect();
            let _ = tx.send(AppEvent::SteamStateRefreshed {
                available,
                registered,
                revision,
            });
            (redraw)();
        })
    }
}

/// Restore targets for a cloud restore, as Kotlin's `GameEditFormState.result`: the whole
/// folder, or each cloud file resolved inside it by `for_restore`.
pub fn restore_targets(
    destination: &str,
    whole_folder: bool,
    names: &[String],
) -> std::io::Result<Vec<SaveTarget>> {
    let destination = destination.trim();
    if destination.is_empty() {
        return Ok(Vec::new());
    }
    if whole_folder {
        return Ok(vec![SaveTarget {
            path: destination.to_string(),
            kind: SaveTargetType::Directory,
            cloud_path: None,
            excluded_folders: Vec::new(),
        }]);
    }
    LocalSaveTargets.for_restore(destination, names)
}

fn dedup_paths(targets: &[SaveTarget]) -> Vec<String> {
    let mut paths: Vec<String> = Vec::new();
    for target in targets {
        if !paths.contains(&target.path) {
            paths.push(target.path.clone());
        }
    }
    paths
}
