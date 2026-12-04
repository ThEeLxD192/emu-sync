//! Status overlays for sync, gameplay, conflicts and errors, laid out like Kotlin's
//! `StatusOverlay`.
//!
//! Only the error notice closes on Escape or a click outside (Kotlin's
//! `Dialog(onDismissRequest = onDismiss)`); every other overlay mirrors a running
//! operation and stays until its buttons or the coordinator change the status.

use crate::{
    components::{
        icons::{paint_glyph, paint_glyph_rotated},
        pill::Pill,
    },
    dialogs::form_fields::primary_button,
    model::AppStatus,
    theme::{
        DIVIDER, ERROR, ON_BACKGROUND, ON_SURFACE, ON_SURFACE_DIM, PRIMARY, SECONDARY, SUCCESS,
        SURFACE, WARNING, bold, glyph,
    },
};
use egui::{
    Align, Color32, FontId, Frame, Id, Label, Layout, Margin, Modal, Rect, RichText, ScrollArea,
    Sense, Stroke, Ui, vec2,
};
use emusync_domain::sync::{Decision, SavePlacementGroup};
use std::time::Duration;

/// Time between spinner frames: about 30 per second turns it smoothly without
/// redrawing at the display's full rate for a whole transfer.
const SPINNER_FRAME: Duration = Duration::from_millis(33);

/// Callbacks the status overlay reports to the application.
pub struct StatusOverlayEvents<'a> {
    pub on_resolve_conflict: &'a mut dyn FnMut(Decision),
    /// One folder index per group, or `None` when the choice is cancelled.
    pub on_choose_save_folders: &'a mut dyn FnMut(Option<Vec<usize>>),
    pub on_retry_post_sync: &'a mut dyn FnMut(),
    pub on_dismiss: &'a mut dyn FnMut(),
}

/// Folder picked for each group of the folder choice on screen, kept across frames.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SaveFolderSelection {
    request: Option<AppStatus>,
    folders: Vec<Option<usize>>,
    answered: bool,
}

impl SaveFolderSelection {
    /// Starts a new folder choice from its suggestions; any other status forgets it.
    pub fn follow(&mut self, status: &AppStatus) {
        if self.request.as_ref() == Some(status) {
            return;
        }
        *self = Self::default();
        if let AppStatus::ChooseSaveFolders { groups, .. } = status {
            self.request = Some(status.clone());
            self.folders = groups.iter().map(|g| g.suggested_folder).collect();
        }
    }

    /// The folder of every group, once each one has been picked.
    pub fn chosen(&self) -> Option<Vec<usize>> {
        self.folders.iter().copied().collect()
    }

    /// Marks the choice as sent so it is shown as syncing until the status changes.
    pub fn mark_answered(&mut self) {
        self.answered = true;
    }

    pub fn is_answered(&self) -> bool {
        self.answered
    }
}

/// Stable id of the option placing group `group` in folder `folder`.
pub fn save_folder_option_id(group: usize, folder: usize) -> Id {
    Id::unique(("save_folder_option", group, folder))
}

/// Renders the overlay for `status`. `conflict_resolved` shows the conflict as syncing
/// right after a choice, as Kotlin does, so the other option cannot be picked; the folder
/// choice behaves the same through `folder_selection`.
pub fn render_status_overlay(
    ctx: &egui::Context,
    status: &AppStatus,
    conflict_resolved: bool,
    folder_selection: &mut SaveFolderSelection,
    events: StatusOverlayEvents<'_>,
) {
    let t = crate::i18n::tr(ctx);
    match status {
        AppStatus::Idle => {}
        AppStatus::Syncing { message } => {
            status_dialog(ctx, glyph::CLOUD_SYNC, message, None, true, PRIMARY)
        }
        AppStatus::Playing => status_dialog(
            ctx,
            glyph::CONTROLLER,
            t.playing,
            Some(t.playing_hint),
            false,
            SUCCESS,
        ),
        AppStatus::Loading => {
            status_dialog(ctx, glyph::HOURGLASS, t.loading, None, true, ON_SURFACE_DIM)
        }
        AppStatus::Conflict { .. } if conflict_resolved => {
            status_dialog(ctx, glyph::CLOUD_SYNC, t.syncing, None, true, PRIMARY)
        }
        AppStatus::Conflict {
            local_date,
            cloud_date,
            game_name,
        } => conflict_dialog(
            ctx,
            game_name,
            local_date,
            cloud_date,
            events.on_resolve_conflict,
        ),
        AppStatus::ChooseSaveFolders { .. } if folder_selection.is_answered() => {
            status_dialog(ctx, glyph::CLOUD_SYNC, t.syncing, None, true, PRIMARY)
        }
        AppStatus::ChooseSaveFolders {
            game_name,
            folders,
            groups,
        } => save_folders_dialog(
            ctx,
            game_name,
            folders,
            groups,
            folder_selection,
            events.on_choose_save_folders,
        ),
        AppStatus::PostSyncFailed {
            game_name,
            reason,
            completed_save_count,
            pending_save_count,
        } => post_sync_failed_dialog(
            ctx,
            &post_sync_failed_message(
                t,
                game_name,
                reason,
                *completed_save_count,
                *pending_save_count,
            ),
            events.on_retry_post_sync,
            events.on_dismiss,
        ),
        AppStatus::Error { message } => error_dialog(ctx, message, events.on_dismiss),
    }
}

/// Body of the post-sync failure notice (Kotlin's `PostSyncFailedDialog`).
pub fn post_sync_failed_message(
    t: &crate::i18n::Texts,
    game_name: &str,
    reason: &str,
    completed_save_count: usize,
    pending_save_count: usize,
) -> String {
    let progress = if completed_save_count == 0 {
        t.drive_not_updated.to_string()
    } else {
        crate::i18n::fill(
            t.post_sync_progress,
            &[
                ("completed", &completed_save_count),
                ("pending", &pending_save_count),
            ],
        )
    };
    crate::i18n::fill(
        t.post_sync_message,
        &[
            ("game", &game_name),
            ("progress", &progress),
            ("reason", &reason),
        ],
    )
}

/// Stable id of a conflict option card ("Local Save" / "Cloud Save"), the same in every
/// language.
pub fn conflict_card_id(key: &str) -> Id {
    Id::unique(("conflict_card", key))
}

/// Inner margin of every status dialog.
const DIALOG_MARGIN: i8 = 28;
/// Space kept between a dialog and the window edges when the dialog is as tall as fits.
const DIALOG_WINDOW_GAP: f32 = 12.0;
/// Space above the dialog buttons plus their height.
const BUTTON_ROW_HEIGHT: f32 = 16.0 + 40.0;
const FOLDER_LIST_MIN_HEIGHT: f32 = 80.0;
const FOLDER_LIST_MAX_HEIGHT: f32 = 300.0;

fn overlay(id: &str, border: Color32) -> Modal {
    Modal::new(Id::unique(id))
        .backdrop_color(Color32::from_black_alpha(160))
        .frame(
            Frame::new()
                .fill(SURFACE)
                .stroke(Stroke::new(1.0, border))
                .corner_radius(20)
                .inner_margin(Margin::same(DIALOG_MARGIN)),
        )
}

fn status_dialog(
    ctx: &egui::Context,
    icon: &str,
    title: &str,
    subtitle: Option<&str>,
    spinning: bool,
    color: Color32,
) {
    overlay("status_dialog", DIVIDER).show(ctx, |ui| {
        ui.set_min_width(280.0);
        ui.set_max_width(380.0);
        ui.vertical_centered(|ui| {
            let (rect, _) = ui.allocate_exact_size(vec2(64.0, 64.0), Sense::hover());
            ui.painter()
                .circle_filled(rect.center(), 32.0, color.gamma_multiply(0.15));
            if spinning {
                // One turn every 1.2 s, as Kotlin's infinite rotation.
                let time = ui.input(|i| i.time) as f32;
                let angle = time / 1.2 * std::f32::consts::TAU;
                paint_glyph_rotated(ui, rect.center(), icon, 32.0, color, angle);
                ui.ctx().request_repaint_after(SPINNER_FRAME);
            } else {
                paint_glyph(ui, rect.center(), icon, 32.0, color);
            }
            ui.add_space(20.0);
            ui.label(RichText::new(title).font(bold(16.0)).color(ON_BACKGROUND));
            if let Some(subtitle) = subtitle {
                ui.add_space(8.0);
                ui.label(RichText::new(subtitle).size(13.0).color(ON_SURFACE_DIM));
            }
        });
    });
}

fn alert_icon(ui: &mut Ui, icon: &str, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(vec2(48.0, 48.0), Sense::hover());
    paint_glyph(ui, rect.center(), icon, 48.0, color);
    ui.add_space(16.0);
}

fn conflict_dialog(
    ctx: &egui::Context,
    game_name: &str,
    local_date: &str,
    cloud_date: &str,
    on_resolve: &mut dyn FnMut(Decision),
) {
    let t = crate::i18n::tr(ctx);
    overlay("conflict_dialog", WARNING.gamma_multiply(0.5)).show(ctx, |ui| {
        ui.set_width(420.0);
        ui.vertical_centered(|ui| {
            alert_icon(ui, glyph::ALERT, WARNING);
            ui.label(
                RichText::new(t.save_conflict)
                    .font(bold(20.0))
                    .color(WARNING),
            );
            ui.add_space(4.0);
            ui.label(RichText::new(game_name).size(14.0).color(ON_SURFACE_DIM));
            ui.add_space(12.0);
        });
        ui.label(
            RichText::new(t.save_conflict_hint)
                .size(13.0)
                .color(ON_SURFACE_DIM),
        );
        ui.add_space(20.0);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 12.0;
            let width = (ui.available_width() - 12.0) / 2.0;
            let local = ("Local Save", t.local_save);
            if conflict_card(ui, width, local, local_date, glyph::COMPUTER, PRIMARY) {
                on_resolve(Decision::UploadLocal);
            }
            let cloud = ("Cloud Save", t.cloud_save);
            if conflict_card(ui, width, cloud, cloud_date, glyph::CLOUD, SECONDARY) {
                on_resolve(Decision::DownloadCloud);
            }
        });
    });
}

fn conflict_card(
    ui: &mut Ui,
    width: f32,
    (key, title): (&str, &str),
    date: &str,
    icon: &str,
    color: Color32,
) -> bool {
    let (rect, _) = ui.allocate_exact_size(vec2(width, 112.0), Sense::hover());
    let response = ui
        .interact(rect, conflict_card_id(key), Sense::click())
        .on_hover_cursor(egui::CursorIcon::PointingHand);
    let fill = if response.hovered() {
        color.gamma_multiply(0.16)
    } else {
        color.gamma_multiply(0.08)
    };
    ui.painter().rect(
        rect,
        12,
        fill,
        Stroke::new(1.0, color.gamma_multiply(0.4)),
        egui::StrokeKind::Inside,
    );
    let top = rect.top() + 12.0;
    paint_glyph(
        ui,
        egui::pos2(rect.center().x, top + 14.0),
        icon,
        28.0,
        color,
    );
    let text_area = Rect::from_min_max(egui::pos2(rect.left() + 8.0, top + 36.0), rect.max);
    let mut text_ui = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(text_area)
            .layout(Layout::top_down(Align::Center)),
    );
    // Not selectable: selectable labels sense clicks and would swallow the card's.
    text_ui.add(Label::new(RichText::new(title).font(bold(14.0)).color(color)).selectable(false));
    text_ui.add_space(4.0);
    text_ui.add(Label::new(RichText::new(date).size(13.0).color(ON_SURFACE_DIM)).selectable(false));
    response.clicked()
}

fn save_folders_dialog(
    ctx: &egui::Context,
    game_name: &str,
    folders: &[String],
    groups: &[SavePlacementGroup],
    selection: &mut SaveFolderSelection,
    on_choose: &mut dyn FnMut(Option<Vec<usize>>),
) {
    let t = crate::i18n::tr(ctx);
    overlay("save_folders_dialog", PRIMARY.gamma_multiply(0.5)).show(ctx, |ui| {
        ui.set_width(460.0);
        ui.vertical_centered(|ui| {
            alert_icon(ui, glyph::CLOUD_DOWNLOAD, PRIMARY);
            ui.label(
                RichText::new(t.choose_save_folders)
                    .font(bold(18.0))
                    .color(PRIMARY),
            );
            ui.add_space(4.0);
            ui.label(RichText::new(game_name).size(14.0).color(ON_SURFACE_DIM));
            ui.add_space(12.0);
        });
        ui.label(
            RichText::new(t.choose_save_folders_hint)
                .size(13.0)
                .color(ON_SURFACE_DIM),
        );
        ui.add_space(16.0);
        // The list gives up height so that the buttons below stay inside short windows.
        let above_list = ui.min_rect().height();
        let list_height = (ctx.content_rect().height()
            - 2.0 * (f32::from(DIALOG_MARGIN) + DIALOG_WINDOW_GAP)
            - above_list
            - BUTTON_ROW_HEIGHT)
            .clamp(FOLDER_LIST_MIN_HEIGHT, FOLDER_LIST_MAX_HEIGHT);
        ScrollArea::vertical()
            .max_height(list_height)
            .show(ui, |ui| {
                for (group_index, group) in groups.iter().enumerate() {
                    ui.label(
                        RichText::new(&group.name)
                            .font(bold(14.0))
                            .color(ON_BACKGROUND),
                    );
                    ui.label(
                        RichText::new(files_summary(t, &group.files))
                            .size(13.0)
                            .color(ON_SURFACE_DIM),
                    );
                    ui.add_space(6.0);
                    for (folder_index, folder) in folders.iter().enumerate() {
                        let picked =
                            selection.folders.get(group_index) == Some(&Some(folder_index));
                        let id = save_folder_option_id(group_index, folder_index);
                        if folder_option(ui, id, folder, picked)
                            && let Some(slot) = selection.folders.get_mut(group_index)
                        {
                            *slot = Some(folder_index);
                        }
                    }
                    ui.add_space(12.0);
                }
            });
        ui.add_space(16.0);
        ui.allocate_ui_with_layout(
            vec2(ui.available_width(), 40.0),
            Layout::right_to_left(Align::Center),
            |ui| {
                ui.spacing_mut().item_spacing.x = 10.0;
                let chosen = selection.chosen();
                let restore = ui
                    .add_enabled_ui(chosen.is_some(), |ui| primary_button(ui, t.restore))
                    .inner;
                if restore.clicked()
                    && let Some(chosen) = chosen
                {
                    selection.mark_answered();
                    on_choose(Some(chosen));
                }
                let cancel = Pill {
                    text: t.cancel,
                    text_color: PRIMARY,
                    font: FontId::proportional(14.0),
                    fill: Color32::TRANSPARENT,
                    stroke: Stroke::new(1.0, DIVIDER),
                    padding: vec2(20.0, 0.0),
                    min_height: 40.0,
                    corner_radius: 20,
                    ..Pill::default()
                };
                if cancel.show(ui).clicked() {
                    selection.mark_answered();
                    on_choose(None);
                }
            },
        );
    });
}

/// "1 file: a" or "3 files: a, b, …".
fn files_summary(t: &crate::i18n::Texts, files: &[String]) -> String {
    let shown: Vec<&str> = files.iter().take(2).map(String::as_str).collect();
    let more = if files.len() > shown.len() {
        ", …"
    } else {
        ""
    };
    let count = if files.len() == 1 {
        t.file_count_one.to_string()
    } else {
        crate::i18n::fill(t.file_count_other, &[("count", &files.len())])
    };
    format!("{count}: {}{more}", shown.join(", "))
}

/// Last three segments of `folder`, enough to tell a game's folders apart.
fn short_folder(folder: &str) -> String {
    let segments: Vec<&str> = folder
        .split(['/', '\\'])
        .filter(|s| !s.is_empty())
        .collect();
    if segments.len() <= 3 {
        folder.to_string()
    } else {
        format!("…/{}", segments[segments.len() - 3..].join("/"))
    }
}

/// A full-width, touch-sized radio row, taller when the path wraps to more lines than fit;
/// returns whether it was picked this frame.
fn folder_option(ui: &mut Ui, id: Id, folder: &str, picked: bool) -> bool {
    let width = ui.available_width();
    let text = ui.painter().layout(
        short_folder(folder),
        FontId::proportional(13.0),
        ON_SURFACE,
        width - 48.0,
    );
    let height = (text.size().y + 16.0).max(40.0);
    let (rect, _) = ui.allocate_exact_size(vec2(width, height), Sense::hover());
    let response = ui
        .interact(rect, id, Sense::click())
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(folder);
    let fill = if picked {
        PRIMARY.gamma_multiply(0.18)
    } else if response.hovered() {
        PRIMARY.gamma_multiply(0.08)
    } else {
        Color32::TRANSPARENT
    };
    let stroke = if picked { PRIMARY } else { DIVIDER };
    ui.painter().rect(
        rect,
        10,
        fill,
        Stroke::new(1.0, stroke),
        egui::StrokeKind::Inside,
    );
    let dot = egui::pos2(rect.left() + 20.0, rect.center().y);
    ui.painter().circle_stroke(
        dot,
        7.0,
        Stroke::new(1.5, if picked { PRIMARY } else { ON_SURFACE_DIM }),
    );
    if picked {
        ui.painter().circle_filled(dot, 3.5, PRIMARY);
    }
    let text_pos = egui::pos2(rect.left() + 36.0, rect.center().y - text.size().y / 2.0);
    ui.painter().galley(text_pos, text, ON_SURFACE);
    ui.add_space(6.0);
    response.clicked()
}

fn post_sync_failed_dialog(
    ctx: &egui::Context,
    message: &str,
    on_retry: &mut dyn FnMut(),
    on_dismiss: &mut dyn FnMut(),
) {
    let t = crate::i18n::tr(ctx);
    overlay("post_sync_failed_dialog", ERROR.gamma_multiply(0.5)).show(ctx, |ui| {
        ui.set_min_width(320.0);
        ui.set_max_width(460.0);
        ui.vertical_centered(|ui| {
            alert_icon(ui, glyph::ALERT, ERROR);
            ui.label(
                RichText::new(t.save_kept_locally)
                    .font(bold(16.0))
                    .color(ERROR),
            );
            ui.add_space(8.0);
            ui.label(RichText::new(message).size(14.0).color(ON_SURFACE));
            ui.add_space(20.0);
        });
        ui.allocate_ui_with_layout(
            vec2(ui.available_width(), 40.0),
            Layout::right_to_left(Align::Center),
            |ui| {
                ui.spacing_mut().item_spacing.x = 10.0;
                if primary_button(ui, t.retry_upload).clicked() {
                    on_retry();
                }
                let keep_local = Pill {
                    text: t.keep_local,
                    text_color: PRIMARY,
                    font: FontId::proportional(14.0),
                    fill: Color32::TRANSPARENT,
                    stroke: Stroke::new(1.0, DIVIDER),
                    padding: vec2(20.0, 0.0),
                    min_height: 40.0,
                    corner_radius: 20,
                    ..Pill::default()
                };
                if keep_local.show(ui).clicked() {
                    on_dismiss();
                }
            },
        );
    });
}

fn error_dialog(ctx: &egui::Context, message: &str, on_dismiss: &mut dyn FnMut()) {
    let t = crate::i18n::tr(ctx);
    let modal = overlay("error_dialog", ERROR.gamma_multiply(0.5)).show(ctx, |ui| {
        ui.set_min_width(300.0);
        ui.set_max_width(420.0);
        ui.vertical_centered(|ui| {
            alert_icon(ui, glyph::ERROR_OUTLINE, ERROR);
            ui.label(RichText::new(t.sync_notice).font(bold(16.0)).color(ERROR));
            ui.add_space(8.0);
        });
        ScrollArea::vertical().max_height(260.0).show(ui, |ui| {
            ui.label(RichText::new(message).size(14.0).color(ON_SURFACE));
        });
        ui.add_space(8.0);
        ui.label(
            RichText::new(t.error_log_hint)
                .size(13.0)
                .color(ON_SURFACE_DIM),
        );
        ui.add_space(20.0);
        ui.vertical_centered(|ui| primary_button(ui, t.close).clicked())
            .inner
    });
    if modal.inner || modal.should_close() {
        on_dismiss();
    }
}
