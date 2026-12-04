//! Coordinates domain, application services, platform adapters, and Tokio background tasks.

pub mod composition;
pub mod interaction;
pub mod library;
pub mod platform;
mod proxy;
pub mod sync;
pub mod updates;

pub use composition::DriveEndpoints;
pub use interaction::{ConflictResolver, InteractionControls, PendingSaveSetup, RetryRunner};
pub use platform::PlatformServices;
pub use proxy::ProxyPolicy;
pub use sync::resolve_effective_targets;
pub use updates::{UpdateServices, UpdateSourceConfig};

use crate::{
    AuthorizedTransferFailure, CloseState, OperationFailure, OperationSupervisor,
    PersistedRecoveryStatus, RecoveryError, RecoveryStatus,
    diagnostic_log::{DiagnosticLog, error_chain},
    drive_recovery::{
        reconcile_conditional_upload, reconcile_created_upload, reconcile_persisted_uploads,
        reconcile_tracked_upload_with_listing,
    },
    events::{AppEvent, EventSender},
    target_types::{resolve_entry_target_kinds, resolve_target_kinds},
};
use composition::{BuiltOrchestrator, drive_connected, format_epoch_ms};
use emusync_application::{UpdateState, library::LoadLibrary};
use emusync_data_drive::{
    DriveHttpClients, DriveHttpPolicy, InteractiveOAuth, ResumableUpload, TransferProgress,
};
use emusync_data_local::{
    ConfigManager, LocalSaveTargets, RecoveryCredentials, RecoveryStore, TrackedError,
};
use emusync_data_updates::ReleaseKey;
use emusync_domain::{
    config::{AppConfig, ConfigurationStore, CredentialStore, Credentials, Language},
    execution::PathPicker,
    library::{GameEntry, SaveTarget},
    sync::{
        Decision, PostSyncFailure, SaveConflict, SavePlacementRequest, SaveSetupResult,
        SaveSynchronizer, SyncEvent, SyncGame,
    },
};
use emusync_platform_desktop::{
    DesktopBrowserLauncher, DesktopSteamLibrary, FilePicker, SteamShortcutManager,
};
use emusync_presentation::{
    actions::UiAction,
    dialogs::update_failure_message,
    i18n::{Texts, fill, sync_text, texts},
    model::{AppStatus, SaveSetupRequest as UiSaveSetupRequest},
};
use std::sync::{
    Arc, Mutex, OnceLock,
    atomic::{AtomicBool, AtomicU64, Ordering},
    mpsc::Sender,
};
use tokio::runtime::Handle;
use tokio_util::sync::CancellationToken;

/// Desktop application coordinator managing async operations and state events.
#[derive(Clone)]
pub struct DesktopCoordinator {
    pub config_manager: ConfigManager,
    pub event_tx: EventSender,
    pub redraw: Arc<dyn Fn() + Send + Sync>,
    pub tokio_handle: Handle,
    pub endpoints: DriveEndpoints,
    pub platform: PlatformServices,
    pub interaction: InteractionControls,
    pub supervisor:
        Arc<tokio::sync::Mutex<OperationSupervisor<AuthorizedTransferFailure<ConfigManager>>>>,
    pub closing: Arc<AtomicBool>,
    pub active_tasks: Arc<Mutex<Vec<tokio::task::JoinHandle<()>>>>,
    pub pending_recovery: Arc<Mutex<Option<String>>>,
    pub is_admitted: Arc<AtomicBool>,
    updates: UpdateServices,
    /// Where releases come from, kept to rebuild `updates` when the proxy policy changes.
    update_source: UpdateSourceConfig,
    /// Whether the Drive and release clients use the environment's proxy.
    proxy_policy: ProxyPolicy,
    /// The key a controlled release server's manifests must be signed with.
    controlled_release_key: ReleaseKey,
    /// Drive HTTP clients, built on first use and shared by every operation so their
    /// connections are reused instead of opened again for each check or sync.
    drive_http: Arc<OnceLock<DriveHttpClients>>,
    /// The interface language, for the messages this coordinator sends.
    pub language: crate::CurrentLanguage,
    /// Where errors and the operations around them are recorded.
    pub log: DiagnosticLog,
}

impl DesktopCoordinator {
    pub fn new(
        config_manager: ConfigManager,
        event_tx: Sender<AppEvent>,
        redraw: Arc<dyn Fn() + Send + Sync>,
        tokio_handle: Handle,
    ) -> Self {
        let steam = DesktopSteamLibrary::new(SteamShortcutManager::new());
        let browser = Arc::new(DesktopBrowserLauncher);
        let picker = Arc::new(FilePicker);
        let scan_revision = Arc::new(AtomicU64::new(0));
        let language = crate::CurrentLanguage::default();
        let interaction = InteractionControls::new(event_tx.clone(), redraw.clone());
        let event_tx = EventSender::new(event_tx, redraw.clone());

        let platform = PlatformServices {
            config_manager: config_manager.clone(),
            steam,
            browser,
            picker,
            event_tx: event_tx.clone(),
            redraw: redraw.clone(),
            tokio_handle: tokio_handle.clone(),
            scan_revision,
            steam_revision: Arc::new(AtomicU64::new(0)),
            language: language.clone(),
            log: DiagnosticLog::disabled(),
        };

        let update_source = UpdateSourceConfig::for_this_build();
        let proxy_policy = ProxyPolicy::default();
        let controlled_release_key = updates::controlled_release_key_for_this_build();
        let updates = UpdateServices::new(
            update_source.clone(),
            proxy_policy,
            controlled_release_key.clone(),
            event_tx.clone(),
            tokio_handle.clone(),
            DiagnosticLog::disabled(),
        );

        Self {
            config_manager,
            event_tx,
            redraw,
            tokio_handle,
            endpoints: DriveEndpoints::default(),
            platform,
            interaction,
            supervisor: Arc::new(tokio::sync::Mutex::new(OperationSupervisor::new())),
            closing: Arc::new(AtomicBool::new(false)),
            active_tasks: Arc::new(Mutex::new(Vec::new())),
            pending_recovery: Arc::new(Mutex::new(None)),
            is_admitted: Arc::new(AtomicBool::new(false)),
            updates,
            update_source,
            proxy_policy,
            controlled_release_key,
            drive_http: Arc::new(OnceLock::new()),
            language,
            log: DiagnosticLog::disabled(),
        }
    }

    /// Records errors and operations in `log`.
    pub fn with_diagnostic_log(mut self, log: DiagnosticLog) -> Self {
        self.platform.log = log.clone();
        self.log = log;
        self.rebuild_updates();
        self
    }

    /// Replaces where releases are checked and downloaded from.
    pub fn with_update_source(mut self, source: UpdateSourceConfig) -> Self {
        self.update_source = source;
        self.rebuild_updates();
        self
    }

    /// Replaces whether the Drive and release clients use the environment's proxy.
    pub fn with_proxy_policy(mut self, proxy_policy: ProxyPolicy) -> Self {
        self.proxy_policy = proxy_policy;
        self.drive_http = Arc::new(OnceLock::new());
        self.rebuild_updates();
        self
    }

    /// Replaces the key a controlled release server's manifests must be signed with.
    pub fn with_controlled_release_key(mut self, release_key: ReleaseKey) -> Self {
        self.controlled_release_key = release_key;
        self.rebuild_updates();
        self
    }

    fn rebuild_updates(&mut self) {
        self.updates = UpdateServices::new(
            self.update_source.clone(),
            self.proxy_policy,
            self.controlled_release_key.clone(),
            self.event_tx.clone(),
            self.tokio_handle.clone(),
            self.log.clone(),
        );
    }

    /// The texts of the current interface language, for the messages this sends.
    pub fn t(&self) -> &'static emusync_presentation::i18n::Texts {
        self.language.texts()
    }

    /// Remembers the interface language, which the UI already shows. Only the language
    /// changes: the rest of the configuration is kept as stored, and nothing is reloaded.
    fn save_language(&self, language: Language) {
        self.language.set(language);
        let config = self.config_manager.clone();
        let coordinator = self.clone();
        let handle = self.tokio_handle.spawn(async move {
            let saved = tokio::task::spawn_blocking(move || {
                config.update(|mut current| {
                    current.language = language;
                    current
                })
            })
            .await;
            let failure = match saved {
                Ok(Ok(_)) => return,
                Ok(Err(err)) => err.to_string(),
                Err(err) => err.to_string(),
            };
            coordinator.log.error(
                "settings",
                format_args!("could not save the language: {failure}"),
            );
            coordinator
                .platform
                .toast_logged_error(|t| t.msg_language_not_saved.to_owned());
        });
        self.track_task(handle);
    }

    /// The shared Drive HTTP clients, built on first use. A failed build is not kept, so
    /// the next operation tries again.
    fn drive_clients(&self) -> Result<DriveHttpClients, reqwest::Error> {
        if let Some(clients) = self.drive_http.get() {
            return Ok(clients.clone());
        }
        let proxy_policy = self.proxy_policy;
        let clients = DriveHttpPolicy::default()
            .build_with(|| proxy_policy.apply(reqwest::Client::builder()))?;
        Ok(self.drive_http.get_or_init(|| clients).clone())
    }

    pub fn with_endpoints(mut self, endpoints: DriveEndpoints) -> Self {
        self.endpoints = endpoints;
        self
    }

    /// Replaces the native file chooser, so tests can script its answers.
    pub fn with_path_picker(
        mut self,
        picker: Arc<dyn PathPicker<Error = std::io::Error> + Send + Sync>,
    ) -> Self {
        self.platform.picker = picker;
        self
    }

    pub fn with_supervisor(
        mut self,
        supervisor: Arc<
            tokio::sync::Mutex<OperationSupervisor<AuthorizedTransferFailure<ConfigManager>>>,
        >,
    ) -> Self {
        self.supervisor = supervisor;
        self
    }

    pub fn supervisor(
        &self,
    ) -> Arc<tokio::sync::Mutex<OperationSupervisor<AuthorizedTransferFailure<ConfigManager>>>>
    {
        self.supervisor.clone()
    }

    pub fn send_event(&self, event: AppEvent) {
        let _ = self.event_tx.send(event);
        (self.redraw)();
    }

    pub fn send_toast(&self, message: impl AsRef<str>) {
        self.send_event(AppEvent::Toast(message.as_ref().to_string()));
    }

    /// Records `message` in English under `topic` and shows it as a toast in the
    /// interface language, saying the log has the details.
    pub fn send_error_toast(
        &self,
        topic: &'static str,
        message: impl Fn(&'static Texts) -> String,
    ) {
        self.platform.log_error_toast(topic, message);
    }

    /// Records `message` in English under `topic` and shows it in the error dialog in
    /// the interface language.
    pub fn send_error_status(
        &self,
        topic: &'static str,
        message: impl Fn(&'static Texts) -> String,
    ) {
        self.platform.log_error_status(topic, message);
    }

    pub fn is_closing(&self) -> bool {
        self.closing.load(Ordering::Acquire)
    }

    pub fn try_acquire_admission(&self) -> bool {
        self.try_acquire_admission_internal(false)
    }

    pub fn try_acquire_admission_for_connect(&self) -> bool {
        self.try_acquire_admission_internal(true)
    }

    fn try_acquire_admission_internal(&self, allow_pending_recovery: bool) -> bool {
        if self.is_closing() {
            return false;
        }
        if !allow_pending_recovery && self.pending_recovery.lock().unwrap().is_some() {
            return false;
        }
        if let Ok(guard) = self.supervisor.try_lock() {
            if guard.is_running() || (!allow_pending_recovery && guard.failure().is_some()) {
                return false;
            }
        } else {
            return false;
        }

        self.is_admitted
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    }

    pub fn release_admission(&self) {
        self.is_admitted.store(false, Ordering::SeqCst);
    }

    pub fn track_task(&self, handle: tokio::task::JoinHandle<()>) {
        let mut tasks = self.active_tasks.lock().unwrap();
        tasks.retain(|t| !t.is_finished());
        tasks.push(handle);
    }

    pub fn record_pending_recovery(&self, reason: String) {
        *self.pending_recovery.lock().unwrap() = Some(reason);
    }

    pub fn clear_pending_recovery(&self) {
        *self.pending_recovery.lock().unwrap() = None;
    }

    pub fn record_transfer_error(&self, error: TrackedError<emusync_data_drive::TransferError>) {
        self.log.error(
            "recovery",
            format_args!("a transfer needs recovery: {}", error_chain(&error)),
        );
        let config = self.config_manager.load().unwrap_or_else(|err| {
            self.log.error(
                "recovery",
                format_args!("the configuration could not be read for the recovery: {err}"),
            );
            AppConfig::default()
        });
        let snapshot = match self.config_manager.snapshot(&config) {
            Ok(s) => s,
            Err(err) => {
                self.log.error(
                    "recovery",
                    format_args!(
                        "the failed transfer was not retained: its credentials could not be recorded: {err}"
                    ),
                );
                return;
            }
        };
        let credentials =
            RecoveryCredentials::new(Arc::new(self.config_manager.clone()), snapshot, config);
        let failure = AuthorizedTransferFailure::new(error, credentials);

        let retained = self
            .supervisor
            .try_lock()
            .is_ok_and(|mut guard| guard.retain_failure(OperationFailure::Operation(failure)));
        if !retained {
            self.log.error(
                "recovery",
                "the failed transfer was not retained: the supervisor is busy or already holds a failure",
            );
        }
    }

    /// Checks for a newer release; a manual check also reports when there is none.
    pub fn check_for_updates(&self, manual: bool) {
        if !self.updates.is_enabled() {
            if manual && self.updates.is_unavailable_by_failure() {
                // The update services recorded the failure when they were built.
                self.platform
                    .toast_logged_error(|t| self.updates.disabled_message(t));
            } else if manual {
                self.send_toast(self.updates.disabled_message(self.t()));
            }
            return;
        }
        let coordinator = self.clone();
        self.updates.check(move |state| {
            if !manual {
                return;
            }
            if state == UpdateState::Idle {
                coordinator.send_toast(coordinator.t().msg_up_to_date);
            } else if update_failure_message(coordinator.t(), &state).is_some() {
                // The update services already recorded the failure.
                coordinator
                    .platform
                    .toast_logged_error(|t| update_failure_message(t, &state).unwrap_or_default());
            }
        });
    }

    /// Installs the downloaded update and closes; never while a sync is running.
    pub fn restart_for_update(&self, path: std::path::PathBuf) {
        if !self.try_acquire_admission() {
            self.send_toast(self.t().msg_finish_before_update);
            return;
        }
        self.log.info(
            "update",
            format_args!("installing the update downloaded to {}", path.display()),
        );
        let coordinator = self.clone();
        let handle = self.tokio_handle.spawn(async move {
            // When it is not applied the update state already explains why.
            coordinator
                .updates
                .restart(path.to_string_lossy().into_owned())
                .await;
            coordinator.release_admission();
        });
        self.track_task(handle);
    }

    pub fn begin_close(&self) {
        self.closing.store(true, Ordering::SeqCst);
        self.updates.abort();
        self.interaction.cancel_active();
        if let Ok(guard) = self.supervisor.try_lock() {
            guard.cancel();
        }
    }

    pub fn poll_close(&self) -> CloseState {
        if self.is_admitted.load(Ordering::SeqCst) {
            return CloseState::Pending;
        }

        // Clean up finished tasks
        {
            let mut tasks = self.active_tasks.lock().unwrap();
            tasks.retain(|t| !t.is_finished());
            if !tasks.is_empty() {
                return CloseState::Pending;
            }
        }

        let Ok(guard) = self.supervisor.try_lock() else {
            return CloseState::Pending;
        };

        guard.cancel();
        if guard.is_running() {
            return CloseState::Pending;
        }

        // Check if there is any pending recovery recorded
        if self.pending_recovery.lock().unwrap().is_some() {
            self.closing.store(false, Ordering::SeqCst);
            return CloseState::RecoveryRequired;
        }

        if guard.failure().is_some() {
            self.closing.store(false, Ordering::SeqCst);
            return CloseState::RecoveryRequired;
        }

        // Ready when no tasks, no failure, no pending recovery
        CloseState::Ready
    }

    /// Loads initial config, scans ROMs, verifies Steam registrations, and checks RecoveryStore.
    pub fn initialize(&self) {
        // Startup check, silent unless a newer release exists.
        self.check_for_updates(false);
        let loader = LoadLibrary::new(self.config_manager.clone(), self.platform.steam.clone());
        match loader.load() {
            Ok(config) => {
                self.language.set(config.language);
                let first = config.entries.first().cloned();
                self.send_event(AppEvent::ConfigReloaded(config.clone()));

                if let Some(entry) = &first {
                    let _ = self.platform.scan_entry_games_async(entry.clone());
                    self.check_sync_entry_background(entry.clone());
                }

                for entry in &config.entries {
                    let reg = self.platform.is_registered_in_steam(entry);
                    self.send_event(AppEvent::SteamRegistrationUpdated {
                        entry_name: entry.common().name.clone(),
                        registered: reg,
                    });
                }

                // Check RecoveryStore on startup
                let recovery_entries =
                    RecoveryStore::new(self.config_manager.path()).and_then(|store| store.list());
                let entries = match recovery_entries {
                    Ok(entries) => entries,
                    Err(err) => {
                        self.log.error(
                            "recovery",
                            format_args!("the recovery records could not be read: {err}"),
                        );
                        Vec::new()
                    }
                };
                if !entries.is_empty() {
                    self.log.info(
                        "recovery",
                        format_args!("{} recovery records found at startup", entries.len()),
                    );
                    self.record_pending_recovery(fill(
                        self.t().msg_pending_recovery,
                        &[("count", &entries.len())],
                    ));
                    self.send_toast(fill(
                        self.t().msg_found_recovery_records,
                        &[("count", &entries.len())],
                    ));
                    if drive_connected(&config) {
                        let coord = self.clone();
                        let handle = self.tokio_handle.spawn(async move {
                            coord.reconcile_persisted_and_report().await;
                        });
                        self.track_task(handle);
                    }
                }
            }
            Err(err) => {
                self.send_error_toast("config", |t| {
                    fill(t.msg_config_load_failed, &[("error", &err)])
                });
            }
        }
    }

    /// Reconciles the persisted uploads, records how each ended, and clears the pending
    /// recovery when every one was recovered.
    async fn reconcile_persisted_and_report(&self) {
        let statuses = match self.reconcile_persisted().await {
            Ok(statuses) => statuses,
            Err(err) => {
                self.log.error(
                    "recovery",
                    format_args!(
                        "the persisted uploads could not be reconciled: {}",
                        error_chain(&err)
                    ),
                );
                return;
            }
        };
        for (record, status) in &statuses {
            self.log.info(
                "recovery",
                format_args!("persisted upload {record}: {status:?}"),
            );
        }
        let all_recovered = !statuses.is_empty()
            && statuses
                .iter()
                .all(|(_, s)| matches!(s, PersistedRecoveryStatus::Recovered));
        if all_recovered {
            self.clear_pending_recovery();
        }
    }

    pub fn handle_action(&self, action: UiAction) {
        match action {
            UiAction::SelectEntry(entry) => {
                if let Some(entry) = entry {
                    let _ = self.platform.scan_entry_games_async(entry.clone());
                    self.check_sync_entry_background(entry);
                }
            }
            UiAction::LaunchGame(item) => {
                if !self.try_acquire_admission() {
                    self.send_toast(self.t().msg_busy_launch_game);
                    return;
                }
                let coord = self.clone();
                let handle = self.tokio_handle.spawn(async move {
                    sync::SyncOperations::execute_launch_game(coord, item).await;
                });
                self.track_task(handle);
            }
            UiAction::OpenEmulator(emulator) => {
                if !self.try_acquire_admission() {
                    self.send_toast(self.t().msg_busy_launch_emulator);
                    return;
                }
                let coord = self.clone();
                let handle = self.tokio_handle.spawn(async move {
                    sync::SyncOperations::execute_open_emulator(coord, emulator).await;
                });
                self.track_task(handle);
            }
            UiAction::SyncEntry(entry) => {
                if !self.try_acquire_admission() {
                    self.send_toast(self.t().msg_busy_sync);
                    return;
                }
                let coord = self.clone();
                let handle = self.tokio_handle.spawn(async move {
                    sync::SyncOperations::execute_sync_entry(coord, entry).await;
                });
                self.track_task(handle);
            }
            UiAction::CheckSyncEntry(entry) => {
                self.check_sync_entry_background(entry);
            }
            UiAction::AddEntry(entry) => {
                if !self.try_acquire_admission() {
                    self.send_toast(self.t().msg_busy_add_category);
                    return;
                }
                let library = library::LibraryManager {
                    config_manager: self.config_manager.clone(),
                    platform: self.platform.clone(),
                };
                let entry = resolve_entry_target_kinds(entry, &LocalSaveTargets);
                library.add_entry(self, entry);
                self.release_admission();
            }
            UiAction::EditEntry { old, new } => {
                if !self.try_acquire_admission() {
                    self.send_toast(self.t().msg_busy_edit_category);
                    return;
                }
                let new = resolve_entry_target_kinds(*new, &LocalSaveTargets);
                library::LibraryManager::edit_entry(self, *old, new);
            }
            UiAction::DeleteEntry(entry) => {
                if !self.try_acquire_admission() {
                    self.send_toast(self.t().msg_busy_delete_category);
                    return;
                }
                let library = library::LibraryManager {
                    config_manager: self.config_manager.clone(),
                    platform: self.platform.clone(),
                };
                library.delete_entry(self, entry);
            }
            UiAction::SetLanguage(language) => self.save_language(language),
            UiAction::ReorderEntries(entries) => {
                if !self.try_acquire_admission() {
                    self.send_toast(self.t().msg_busy_reorder);
                    return;
                }
                let library = library::LibraryManager {
                    config_manager: self.config_manager.clone(),
                    platform: self.platform.clone(),
                };
                library.reorder_entries(self, entries);
            }
            UiAction::EditGameOverride {
                item,
                title,
                targets,
                cover_path,
            } => {
                if !self.try_acquire_admission() {
                    self.send_toast(self.t().msg_busy_edit_game);
                    return;
                }
                let targets = resolve_target_kinds(targets, &LocalSaveTargets);
                library::LibraryManager::edit_game_override(self, item, title, targets, cover_path);
            }
            UiAction::CancelSaveSetup { request_id } => {
                self.interaction.cancel_save_setup_for(request_id)
            }
            UiAction::CompleteSaveSetup {
                request,
                targets,
                title,
                cover_path,
                restore,
            } => {
                // Claim the request first: without a live one nothing is written.
                let Some(pending) = self.interaction.take_save_setup(request.id) else {
                    return;
                };
                let targets = match restore {
                    None => targets,
                    // Rebuilt here rather than trusting the form, as Kotlin's `result`.
                    Some(choice) => match platform::restore_targets(
                        &choice.destination,
                        choice.whole_folder,
                        &request.cloud_file_names,
                    ) {
                        Ok(targets) if !targets.is_empty() => targets,
                        Ok(_) => {
                            self.send_toast(self.t().msg_no_restore_location);
                            pending.cancel();
                            return;
                        }
                        Err(err) => {
                            self.log.error(
                                "library",
                                format_args!(
                                    "no restore location in {}: {err}",
                                    choice.destination
                                ),
                            );
                            self.send_toast(self.t().msg_no_restore_location);
                            pending.cancel();
                            return;
                        }
                    },
                };
                let targets = resolve_target_kinds(targets, &LocalSaveTargets);
                self.complete_save_setup(pending, *request, targets, title, cover_path);
            }
            UiAction::EditGame(item) => {
                let handle = self.platform.load_game_edit(item);
                self.track_task(handle);
            }
            UiAction::PreviewRestorePaths {
                request_id,
                destination,
                names,
            } => {
                let handle = self
                    .platform
                    .preview_restore_paths(request_id, destination, names);
                self.track_task(handle);
            }
            UiAction::ToggleSteam(entry) => {
                if !self.try_acquire_admission() {
                    self.send_toast(self.t().msg_busy_toggle_steam);
                    return;
                }
                self.platform.toggle_steam(entry);
                self.release_admission();
            }
            UiAction::ConnectDrive {
                client_id,
                client_secret,
            } => {
                self.connect_drive(client_id, client_secret);
            }
            UiAction::UnlinkDrive => {
                self.unlink_drive();
            }
            UiAction::CheckForUpdates { manual } => self.check_for_updates(manual),
            UiAction::DownloadUpdate(info) => {
                if self.updates.is_enabled() {
                    self.updates.download(info);
                } else {
                    self.send_toast(self.updates.disabled_message(self.t()));
                }
            }
            UiAction::RestartApp(path) => self.restart_for_update(path),
            UiAction::ResolveConflict(decision) => {
                self.interaction.resolve_conflict(decision);
            }
            UiAction::ResolveSaveFolders(choice) => {
                self.interaction.resolve_placement(choice);
            }
            UiAction::RetryPostSync => {
                if let Some((failure, runner)) = self.interaction.take_retry() {
                    if !self.try_acquire_admission() {
                        self.send_toast(self.t().msg_busy_retry);
                        self.interaction.set_retry(failure, runner);
                        return;
                    }
                    let coord = self.clone();
                    let handle = self.tokio_handle.spawn(async move {
                        runner(failure).await;
                        coord.release_admission();
                    });
                    self.track_task(handle);
                }
            }
            UiAction::ClearStatus => {
                self.interaction.cancel_active();
                // Clear pending status only if no active transfer or recovery is holding exclusion
                if !self.is_admitted.load(Ordering::Acquire)
                    && self.pending_recovery.lock().unwrap().is_none()
                {
                    self.send_event(AppEvent::StatusChanged(AppStatus::Idle));
                }
            }
            UiAction::OpenConfigDirectory => {
                self.platform.open_config_dir();
            }
            UiAction::OpenLog => {
                let handle = self.platform.open_log();
                self.track_task(handle);
            }
            UiAction::PickPath {
                request_id,
                target,
                mode,
                initial_path,
            } => {
                let handle = self
                    .platform
                    .pick_path(request_id, target, mode, initial_path);
                self.track_task(handle);
            }
            UiAction::DetectSaveTargetType { index, path } => {
                let handle = self.platform.detect_save_target_type(index, path);
                self.track_task(handle);
            }
            UiAction::Exit => {
                self.begin_close();
            }
        }
    }

    pub fn check_sync_entry_background(&self, entry: GameEntry) {
        if self.is_closing() {
            return;
        }
        let coord = self.clone();
        let handle = self.tokio_handle.spawn(async move {
            sync::SyncOperations::execute_check_sync_entry(coord, entry).await;
        });
        self.track_task(handle);
    }

    /// Writes the setup and answers `pending`, which the caller already claimed with
    /// `take_save_setup`; every path answers it exactly once.
    pub fn complete_save_setup(
        &self,
        pending: PendingSaveSetup,
        request: UiSaveSetupRequest,
        targets: Vec<SaveTarget>,
        title: Option<String>,
        cover_path: Option<String>,
    ) {
        let item = request.item.clone();
        let entry_name = item.entry.common().name.clone();

        let config = match self.config_manager.load() {
            Ok(c) => c,
            Err(e) => {
                self.send_error_toast("library", |t| {
                    fill(t.msg_config_load_failed, &[("error", &e)])
                });
                pending.cancel();
                return;
            }
        };

        let Some(current_entry) = config
            .entries
            .iter()
            .find(|e| e.common().name == entry_name)
        else {
            self.send_toast(self.t().msg_category_missing);
            pending.cancel();
            return;
        };

        let rom_path_str = item
            .rom_file
            .as_ref()
            .map(|p| p.to_string_lossy().to_string());
        let current_game = SyncGame {
            name: item.name.clone(),
            entry: current_entry.clone(),
            rom_path: rom_path_str.clone(),
            effective_title: item.effective_title(),
            save_targets: targets.clone(),
        };

        let changes = emusync_application::library::GameOverrideChanges {
            title,
            cover_path,
            targets: targets.clone(),
        };

        let updated_entry = emusync_application::library::build_game_entry(&current_game, &changes);

        // Commit configuration
        match self.config_manager.update(|mut cfg| {
            if let Some(e) = cfg
                .entries
                .iter_mut()
                .find(|e| e.common().name == entry_name)
            {
                *e = updated_entry.clone();
            }
            cfg
        }) {
            Ok(updated) => {
                self.send_event(AppEvent::ConfigReloaded(updated));
                let _ = self.platform.scan_entry_games_async(updated_entry.clone());
                let updated_game = SyncGame {
                    name: item.name.clone(),
                    entry: updated_entry,
                    rom_path: rom_path_str,
                    effective_title: current_game.effective_title,
                    save_targets: targets.clone(),
                };
                // Respond to the waiting SaveSetup future so it continues its single execution
                pending.complete(SaveSetupResult {
                    game: updated_game,
                    targets,
                });
                (self.redraw)();
            }
            Err(err) => {
                self.send_error_toast("library", |t| {
                    fill(t.msg_game_setup_failed, &[("error", &err)])
                });
                pending.cancel();
            }
        }
    }

    pub fn build_orchestrator(&self, config: &AppConfig) -> Result<BuiltOrchestrator, String> {
        let cancel = CancellationToken::new();
        self.interaction.set_cancel_token(cancel.clone());

        let event_tx = self.event_tx.clone();
        let redraw = self.redraw.clone();
        let transfer_progress: Arc<dyn Fn(TransferProgress) + Send + Sync> = {
            let tx = event_tx.clone();
            let language = self.language.clone();
            let red = redraw.clone();
            Arc::new(move |progress: TransferProgress| {
                let percent = progress
                    .total
                    .filter(|&t| t > 0)
                    .map(|total| (progress.transferred * 100) / total);
                let t = language.texts();
                let message = if let Some(pct) = percent {
                    fill(
                        t.msg_syncing_file_percent,
                        &[("name", &progress.name), ("percent", &pct)],
                    )
                } else {
                    fill(t.msg_syncing_file, &[("name", &progress.name)])
                };
                let _ = tx.send(AppEvent::StatusChanged(AppStatus::Syncing { message }));
                (red)();
            })
        };

        let interaction = self.interaction.clone();
        let retry_runner_slot: Arc<Mutex<Option<RetryRunner>>> = Arc::new(Mutex::new(None));
        let retry_runner_slot_status = retry_runner_slot.clone();
        let interaction_status = interaction.clone();

        let language = self.language.clone();
        let log = self.log.clone();
        let on_status = move |event: SyncEvent| {
            let english = texts(Language::English);
            match &event {
                SyncEvent::Idle => {
                    let _ = event_tx.send(AppEvent::StatusChanged(AppStatus::Idle));
                }
                SyncEvent::Syncing(msg) => {
                    let _ = event_tx.send(AppEvent::StatusChanged(AppStatus::Syncing {
                        message: sync_text(language.texts(), msg),
                    }));
                }
                SyncEvent::Playing => {
                    let _ = event_tx.send(AppEvent::StatusChanged(AppStatus::Playing));
                }
                SyncEvent::Error(err) => {
                    log.error("sync", sync_text(english, err));
                    let _ = event_tx.send(AppEvent::StatusChanged(AppStatus::Error {
                        message: sync_text(language.texts(), err),
                    }));
                }
                SyncEvent::Conflict(conflict) => {
                    log.info(
                        "sync",
                        format_args!(
                            "conflict in '{}': local save from {}, cloud save from {}",
                            conflict.game_name,
                            format_epoch_ms(conflict.local_modified_ms),
                            format_epoch_ms(conflict.cloud_modified_ms)
                        ),
                    );
                    interaction_status.on_conflict(conflict.clone());
                    let _ = event_tx.send(AppEvent::StatusChanged(AppStatus::Conflict {
                        local_date: format_epoch_ms(conflict.local_modified_ms),
                        cloud_date: format_epoch_ms(conflict.cloud_modified_ms),
                        game_name: conflict.game_name.clone(),
                    }));
                }
                SyncEvent::ChooseSaveFolders(request) => {
                    log.info(
                        "sync",
                        format_args!(
                            "'{}' has cloud saves without a local folder; asking where they go",
                            request.game_name
                        ),
                    );
                    interaction_status.on_placement(request.clone());
                    let _ = event_tx.send(AppEvent::StatusChanged(AppStatus::ChooseSaveFolders {
                        game_name: request.game_name.clone(),
                        folders: request.folders.clone(),
                        groups: request.groups.clone(),
                    }));
                }
                SyncEvent::PostSyncFailed(failure) => {
                    log.error(
                        "sync",
                        format_args!(
                            "uploading the saves of '{}' after playing failed ({} uploaded, {} pending): {}",
                            failure.game_name,
                            failure.completed_save_count,
                            failure.pending_save_count,
                            sync_text(english, &failure.reason)
                        ),
                    );
                    if let Some(runner) = retry_runner_slot_status.lock().unwrap().as_ref() {
                        interaction_status.set_retry(failure.clone(), runner.clone());
                    }
                    let _ = event_tx.send(AppEvent::StatusChanged(AppStatus::PostSyncFailed {
                        game_name: failure.game_name.clone(),
                        reason: sync_text(language.texts(), &failure.reason),
                        completed_save_count: failure.completed_save_count,
                        pending_save_count: failure.pending_save_count,
                    }));
                }
            }
            (redraw)();
        };

        let built = composition::build_orchestrator(
            self.t(),
            self.drive_clients()
                .map_err(|e| fill(self.t().msg_http_config_failed, &[("error", &e)]))?,
            &self.config_manager,
            &self.platform.steam,
            &self.platform.browser,
            &self.endpoints,
            config,
            cancel,
            transfer_progress,
            on_status,
        )?;

        let orch_resolve = built.orchestrator.clone();
        self.interaction.set_conflict_resolver(Arc::new(
            move |conflict: &SaveConflict, decision: Decision| {
                orch_resolve.resolve_conflict(conflict, decision);
            },
        ));

        let orch_place = built.orchestrator.clone();
        self.interaction.set_placement_resolver(Arc::new(
            move |request: &SavePlacementRequest, choice: Option<Vec<usize>>| {
                orch_place.resolve_save_placement(request, choice);
            },
        ));

        let orch_retry = built.orchestrator.clone();
        let retained_retry = built.retained.clone();
        let retry_interaction = self.interaction.clone();
        let coord_clone = self.clone();
        let retry_runner: RetryRunner = Arc::new(move |failure: PostSyncFailure| {
            let orch = orch_retry.clone();
            let retained = retained_retry.clone();
            let inter = retry_interaction.clone();
            let coord = coord_clone.clone();
            Box::pin(async move {
                let retry_res = orch.retry_post_sync(&failure).await;
                if retained.has_error()
                    && let Some(err) = retained.quarantine_and_take_error().await
                {
                    let detail = err.to_string();
                    coord.log.error(
                        "sync",
                        format_args!("retrying the upload failed during the transfer: {detail}"),
                    );
                    coord.record_transfer_error(err);
                    inter
                        .event_tx
                        .send(AppEvent::StatusChanged(AppStatus::Error {
                            message: fill(coord.t().msg_retry_failed, &[("detail", &detail)]),
                        }))
                        .ok();
                    return;
                }
                if let Err(e) = retry_res {
                    let message = retained.take_notice().unwrap_or(e);
                    coord.log.error(
                        "sync",
                        format_args!("retrying the upload failed: {message}"),
                    );
                    inter
                        .event_tx
                        .send(AppEvent::StatusChanged(AppStatus::Error { message }))
                        .ok();
                }
            })
        });

        *retry_runner_slot.lock().unwrap() = Some(retry_runner);

        Ok(built)
    }

    pub fn build_check_orchestrator(
        &self,
        config: &AppConfig,
    ) -> Result<BuiltOrchestrator, String> {
        let cancel = CancellationToken::new();
        let transfer_progress: Arc<dyn Fn(TransferProgress) + Send + Sync> = Arc::new(|_| {});
        let on_status = |_| {};

        composition::build_orchestrator(
            self.t(),
            self.drive_clients()
                .map_err(|e| fill(self.t().msg_http_config_failed, &[("error", &e)]))?,
            &self.config_manager,
            &self.platform.steam,
            &self.platform.browser,
            &self.endpoints,
            config,
            cancel,
            transfer_progress,
            on_status,
        )
    }

    pub fn connect_drive(&self, client_id: String, client_secret: String) {
        if !self.try_acquire_admission_for_connect() {
            self.send_toast(self.t().msg_busy_connect_drive);
            return;
        }

        let id = client_id.trim().to_string();
        let secret = client_secret.trim().to_string();
        if id.is_empty() || secret.is_empty() {
            self.send_toast(self.t().msg_credentials_empty);
            self.release_admission();
            return;
        }

        let config = match self.config_manager.update_credentials(|_| {
            Some(Credentials {
                client_id: id,
                client_secret: secret,
                refresh_token: None,
            })
        }) {
            Ok(cfg) => cfg,
            Err(e) => {
                self.send_error_toast("drive", |t| {
                    fill(t.msg_credentials_not_saved, &[("error", &e)])
                });
                self.release_admission();
                return;
            }
        };

        self.log.info("drive", "connecting Google Drive");
        self.send_event(AppEvent::ConfigReloaded(config.clone()));
        self.send_toast(self.t().msg_opening_browser);

        let clients = match self.drive_clients() {
            Ok(c) => c,
            Err(e) => {
                let detail = error_chain(&e);
                self.send_error_toast("drive", |t| {
                    fill(t.msg_http_client_error, &[("error", &detail)])
                });
                self.release_admission();
                return;
            }
        };

        let oauth = InteractiveOAuth::with_endpoints(
            clients.metadata,
            self.config_manager.clone(),
            self.platform.browser.clone(),
            self.endpoints.token_endpoint.clone(),
            self.endpoints.authorization_endpoint.clone(),
            self.endpoints.oauth_address,
            self.endpoints.redirect_uri.clone(),
        );

        let coord = self.clone();
        let handle = self.tokio_handle.spawn(async move {
            match oauth.authorize_scoped(&config, true).await {
                Ok(_) => {
                    match coord.config_manager.load() {
                        Ok(updated) => coord.send_event(AppEvent::ConfigReloaded(updated)),
                        Err(err) => coord.log.error(
                            "drive",
                            format_args!(
                                "the configuration could not be read after connecting: {err}"
                            ),
                        ),
                    }
                    coord.log.info("drive", "Google Drive connected");
                    coord.send_toast(coord.t().msg_drive_connected);
                    // Reconcile any existing persisted uploads upon connecting
                    coord.reconcile_persisted_and_report().await;
                }
                Err(err) => {
                    let detail = error_chain(&err);
                    coord.send_error_toast("drive", |t| {
                        fill(t.msg_drive_authorization_failed, &[("error", &detail)])
                    });
                }
            }
            coord.release_admission();
        });
        self.track_task(handle);
    }

    pub fn unlink_drive(&self) {
        if !self.try_acquire_admission() {
            self.send_toast(self.t().msg_busy_disconnect_drive);
            return;
        }

        match self.config_manager.update_credentials(|curr| {
            curr.map(|c| Credentials {
                refresh_token: None,
                ..c
            })
        }) {
            Ok(updated) => {
                self.log.info("drive", "Google Drive disconnected");
                self.send_event(AppEvent::ConfigReloaded(updated));
                self.send_toast(self.t().msg_drive_disconnected);
            }
            Err(err) => {
                self.send_error_toast("drive", |t| {
                    fill(t.msg_drive_disconnect_failed, &[("error", &err)])
                });
            }
        }
        self.release_admission();
    }

    pub async fn reconcile_active(&self) -> Result<RecoveryStatus, RecoveryError> {
        let config = self.config_manager.load().map_err(RecoveryError::Local)?;
        if !drive_connected(&config) {
            return Err(RecoveryError::NoFailure);
        }

        let clients = self
            .drive_clients()
            .map_err(|_| RecoveryError::UnsupportedFailure)?;
        let oauth = InteractiveOAuth::with_endpoints(
            clients.metadata.clone(),
            self.config_manager.clone(),
            self.platform.browser.clone(),
            self.endpoints.token_endpoint.clone(),
            self.endpoints.authorization_endpoint.clone(),
            self.endpoints.oauth_address,
            self.endpoints.redirect_uri.clone(),
        );
        let (token, _) = oauth
            .authorize_scoped(&config, false)
            .await
            .map_err(|_| RecoveryError::UnsupportedFailure)?;

        let resumable =
            ResumableUpload::new(clients.metadata.clone(), self.endpoints.upload_v3.clone());
        let listing = emusync_data_drive::DriveListing::new(
            clients.metadata.clone(),
            self.endpoints.files_v3.clone(),
        );

        let history = Arc::new(
            emusync_data_local::SyncHistoryStore::new(self.config_manager.path())
                .map_err(RecoveryError::Local)?,
        );
        let recovery_store =
            Arc::new(RecoveryStore::new(self.config_manager.path()).map_err(RecoveryError::Local)?);
        let tracked = Arc::new(
            emusync_data_local::TrackedFileSync::new((), history).with_recovery(recovery_store),
        );

        let mut supervisor = self.supervisor.lock().await;

        // Try conditional reconciliation first, then resumable
        if let Ok(status) =
            reconcile_conditional_upload(&mut *supervisor, &listing, &tracked, &token).await
        {
            if status == RecoveryStatus::Recovered {
                *self.pending_recovery.lock().unwrap() = None;
            }
            return Ok(status);
        }

        if let Ok(status) =
            reconcile_created_upload(&mut *supervisor, &listing, &tracked, &token).await
        {
            if status == RecoveryStatus::Recovered {
                *self.pending_recovery.lock().unwrap() = None;
            }
            return Ok(status);
        }

        let status = reconcile_tracked_upload_with_listing(
            &mut *supervisor,
            &resumable,
            &listing,
            &tracked,
            &token,
        )
        .await?;

        if status == RecoveryStatus::Recovered {
            *self.pending_recovery.lock().unwrap() = None;
        }

        Ok(status)
    }

    pub async fn reconcile_persisted(
        &self,
    ) -> Result<Vec<(String, PersistedRecoveryStatus)>, RecoveryError> {
        let config = self.config_manager.load().map_err(RecoveryError::Local)?;
        if !drive_connected(&config) {
            return Err(RecoveryError::NoFailure);
        }

        let clients = self
            .drive_clients()
            .map_err(|_| RecoveryError::UnsupportedFailure)?;
        let oauth = InteractiveOAuth::with_endpoints(
            clients.metadata.clone(),
            self.config_manager.clone(),
            self.platform.browser.clone(),
            self.endpoints.token_endpoint.clone(),
            self.endpoints.authorization_endpoint.clone(),
            self.endpoints.oauth_address,
            self.endpoints.redirect_uri.clone(),
        );
        let (token, _) = oauth
            .authorize_scoped(&config, false)
            .await
            .map_err(|_| RecoveryError::UnsupportedFailure)?;

        let listing = emusync_data_drive::DriveListing::new(
            clients.metadata.clone(),
            self.endpoints.files_v3.clone(),
        );

        let history = Arc::new(
            emusync_data_local::SyncHistoryStore::new(self.config_manager.path())
                .map_err(RecoveryError::Local)?,
        );
        let store =
            Arc::new(RecoveryStore::new(self.config_manager.path()).map_err(RecoveryError::Local)?);
        let tracked = Arc::new(
            emusync_data_local::TrackedFileSync::new((), history).with_recovery(store.clone()),
        );

        let snapshot = self
            .config_manager
            .snapshot(&config)
            .map_err(RecoveryError::Local)?;
        let credentials =
            RecoveryCredentials::new(Arc::new(self.config_manager.clone()), snapshot, config);

        reconcile_persisted_uploads(store, &listing, &tracked, &token, credentials).await
    }
}
