//! The folder options of the save folder choice with long paths: every option keeps its whole
//! path inside its own row, rows never overlap, any point of a row picks it, and the dialog
//! still answers in the smallest window the app allows.
//!
//! The dialog is drawn with the application fonts (`configure_egui_theme`), as the app does:
//! how a path wraps depends on the real width of its text.

use crate::common;

use egui::{Context, Event, Pos2, RawInput, Rect, Shape, pos2, vec2};
use emusync_domain::{config::Language, sync::SavePlacementGroup};
use emusync_presentation::{
    AppStatus, EmuSyncApp, UiAction, configure_egui_theme, dialogs::save_folder_option_id,
};

/// Smallest window the app allows, in points.
const MIN_WINDOW: Rect = Rect {
    min: Pos2::ZERO,
    max: pos2(600.0, 480.0),
};
/// A row is at least this tall, so it stays easy to hit with a finger.
const MIN_ROW_HEIGHT: f32 = 40.0;
/// Two edges closer than this are not counted as overlapping (pixel rounding).
const TOLERANCE: f32 = 0.5;
/// How far inside a row's edges the edge clicks land: inside its rounded corners too.
const EDGE_INSET: f32 = 4.0;

/// A Linux path of two segments with no space to break at: it is shown whole and can only
/// wrap in the middle of a word. Far wider than the dialog on a single line.
const NO_SPACE_FOLDER: &str = concat!(
    "/sd/",
    "CUSA13795-SAVEDATA-0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF",
    "0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF",
    "0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF",
    "0123456789ABCDEF0123456789ABCDEF-slot1",
);
const SHORT_FOLDER: &str = "/saves/a";
/// A Windows path; only its last three segments are shown, joined with `/`.
const WINDOWS_FOLDER: &str = concat!(
    "C:\\Users\\Player\\Documents\\My Games\\Ys Origin\\",
    "SaveDataWithAnExtremelyLongNameThatHasNoSpacesAnywhereInsideItJustLettersAndDigits",
    "0123456789ABCDEFGHIJ",
);
const WINDOWS_FOLDER_SHOWN: &str = concat!(
    "…/My Games/Ys Origin/",
    "SaveDataWithAnExtremelyLongNameThatHasNoSpacesAnywhereInsideItJustLettersAndDigits",
    "0123456789ABCDEFGHIJ",
);
/// A path with spaces; only its last three segments are shown.
const SPACED_FOLDER: &str = concat!(
    "/run/media/deck/Steam Library On The Removable Card With A Long Label/",
    "compatdata 1245620 pfx drive c users steamuser AppData Roaming Game Saves",
);
const SPACED_FOLDER_SHOWN: &str = concat!(
    "…/deck/Steam Library On The Removable Card With A Long Label/",
    "compatdata 1245620 pfx drive c users steamuser AppData Roaming Game Saves",
);

fn group(name: &str) -> SavePlacementGroup {
    SavePlacementGroup {
        name: name.to_string(),
        files: vec![format!("{name}/SYS-DATA.sav")],
        suggested_folder: None,
    }
}

fn folder_choice(folders: &[&str], group_count: usize) -> AppStatus {
    AppStatus::ChooseSaveFolders {
        game_name: "Crash Team Racing".to_string(),
        folders: folders.iter().map(|folder| folder.to_string()).collect(),
        groups: (0..group_count)
            .map(|index| group(&format!("savedata{index}")))
            .collect(),
    }
}

/// A headless window of the app with the application fonts, showing `status`.
struct Window {
    ctx: Context,
    app: EmuSyncApp,
    screen: Rect,
}

/// A text painted in one frame: its string, where it is painted and whether it was cut.
struct PaintedText {
    text: String,
    rect: Rect,
    is_elided: bool,
}

impl Window {
    fn new(status: AppStatus, screen: Rect, language: Language) -> Self {
        let ctx = Context::default();
        configure_egui_theme(&ctx);
        let mut config = common::config_with(Vec::new(), None);
        config.language = language;
        let mut app = EmuSyncApp::new();
        app.state.config = Some(config);
        app.state.status = status;
        Self { ctx, app, screen }
    }

    fn frame(&mut self, events: Vec<Event>) -> Vec<PaintedText> {
        let input = RawInput {
            screen_rect: Some(self.screen),
            events,
            ..RawInput::default()
        };
        let app = &mut self.app;
        let output = self.ctx.run_ui(input, |ui| app.update(ui));
        let texts = output
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                Shape::Text(text) => Some(PaintedText {
                    text: text.galley.text().to_string(),
                    rect: text.visual_bounding_rect(),
                    is_elided: text.galley.elided,
                }),
                _ => None,
            })
            .collect();
        output.drop_without_applying_deltas();
        texts
    }

    fn row(&self, group: usize, folder: usize) -> Rect {
        self.ctx
            .read_response(save_folder_option_id(group, folder))
            .unwrap_or_else(|| panic!("the option of group {group} folder {folder} is shown"))
            .rect
    }

    /// Frames until the rows of `group` stop moving; returns the texts of the last one.
    fn settle(&mut self, group: usize, folder_count: usize) -> Vec<PaintedText> {
        let rows = |window: &Self| -> Option<Vec<Rect>> {
            (0..folder_count)
                .map(|folder| {
                    window
                        .ctx
                        .read_response(save_folder_option_id(group, folder))
                        .map(|response| response.rect)
                })
                .collect()
        };
        let mut previous = None;
        let mut stable_frames = 0;
        for _ in 0..30 {
            let texts = self.frame(Vec::new());
            let current = rows(self);
            stable_frames = if current.is_some() && current == previous {
                stable_frames + 1
            } else {
                0
            };
            if stable_frames >= 3 {
                return texts;
            }
            previous = current;
        }
        panic!("the folder options never settled");
    }

    /// Presses and releases the primary button at `pos`, then moves the pointer off the
    /// dialog (without clicking) so no tooltip stays over it.
    fn click(&mut self, pos: Pos2) {
        let mut frames = common::click_at(pos);
        frames.push(vec![Event::PointerMoved(pos2(1.0, 1.0))]);
        for events in frames {
            self.frame(events);
        }
    }

    /// Clicks the painted text `label` once the layout settled.
    fn click_text(&mut self, label: &str) {
        let center = self
            .settle_text(label)
            .unwrap_or_else(|| panic!("`{label}` is painted"))
            .center();
        self.click(center);
    }

    fn settle_text(&mut self, label: &str) -> Option<Rect> {
        let mut previous = None;
        for _ in 0..30 {
            let current = self
                .frame(Vec::new())
                .into_iter()
                .find(|painted| painted.text == label)
                .map(|painted| painted.rect);
            if current.is_some() && current == previous {
                return current;
            }
            previous = current;
        }
        previous
    }
}

/// A point inside a row, from the row's rectangle.
type PointInRow = fn(Rect) -> Pos2;

fn assert_apart(first: (&str, Rect), second: (&str, Rect)) {
    let overlap = first.1.intersect(second.1);
    assert!(
        overlap.width() <= TOLERANCE || overlap.height() <= TOLERANCE,
        "the row of `{}` at {:?} overlaps the row of `{}` at {:?}",
        first.0,
        first.1,
        second.0,
        second.1
    );
}

#[test]
fn long_folder_paths_grow_their_rows_and_keep_their_whole_text_inside_them() {
    let folders = [NO_SPACE_FOLDER, SHORT_FOLDER, WINDOWS_FOLDER, SPACED_FOLDER];
    let shown = [
        NO_SPACE_FOLDER,
        SHORT_FOLDER,
        WINDOWS_FOLDER_SHOWN,
        SPACED_FOLDER_SHOWN,
    ];
    let mut window = Window::new(
        folder_choice(&folders, 2),
        common::screen(),
        Language::English,
    );
    let texts = window.settle(1, folders.len());

    let mut rows: Vec<(&str, Rect)> = Vec::new();
    for group in 0..2 {
        for (folder, text) in shown.iter().enumerate() {
            rows.push((text, window.row(group, folder)));
        }
    }
    for (index, (text, row)) in rows.iter().enumerate() {
        assert!(
            row.height() >= MIN_ROW_HEIGHT - TOLERANCE,
            "the row of `{text}` is only {} points tall",
            row.height()
        );
        for other in &rows[index + 1..] {
            assert_apart((text, *row), *other);
        }
    }
    // Each path is painted once per group; pair each painting with the row it falls in.
    for text in shown {
        let paintings: Vec<&PaintedText> = texts.iter().filter(|p| p.text == text).collect();
        assert_eq!(paintings.len(), 2, "`{text}` is painted once per group");
        for painting in paintings {
            assert!(!painting.is_elided, "`{text}` is cut short");
            let own_rows: Vec<Rect> = rows
                .iter()
                .filter(|(row_text, row)| *row_text == text && row.contains(painting.rect.center()))
                .map(|(_, row)| *row)
                .collect();
            let [own_row] = own_rows.as_slice() else {
                panic!(
                    "`{text}` at {:?} is not inside one of its rows",
                    painting.rect
                );
            };
            assert!(
                own_row.expand(TOLERANCE).contains_rect(painting.rect),
                "`{text}` at {:?} spills out of its row {own_row:?}",
                painting.rect
            );
        }
    }
    // A path that cannot fit on one line makes its row taller than a one-line row.
    let short_row = window.row(0, 1);
    for (folder, text) in [(0, NO_SPACE_FOLDER), (2, WINDOWS_FOLDER_SHOWN)] {
        let row = window.row(0, folder);
        assert!(
            row.height() > short_row.height() + TOLERANCE,
            "the row of `{text}` ({row:?}) did not grow past the short one ({short_row:?})"
        );
    }
}

#[test]
fn clicking_any_point_of_a_tall_folder_row_picks_that_folder_and_not_its_neighbour() {
    // The tall row comes first, so its bottom edge sits right above the short row.
    let folders = [NO_SPACE_FOLDER, SHORT_FOLDER];
    let points: [(&str, PointInRow); 6] = [
        ("top left", |row| {
            row.left_top() + vec2(EDGE_INSET, EDGE_INSET)
        }),
        ("top right", |row| {
            row.right_top() + vec2(-EDGE_INSET, EDGE_INSET)
        }),
        ("bottom left", |row| {
            row.left_bottom() + vec2(EDGE_INSET, -EDGE_INSET)
        }),
        ("bottom right", |row| {
            row.right_bottom() - vec2(EDGE_INSET, EDGE_INSET)
        }),
        ("center", |row| row.center()),
        ("middle of the right edge", |row| {
            pos2(row.right() - EDGE_INSET, row.center().y)
        }),
    ];
    for folder in 0..folders.len() {
        for (where_clicked, point) in points {
            let mut window = Window::new(
                folder_choice(&folders, 1),
                common::screen(),
                Language::English,
            );
            window.settle(0, folders.len());
            let row = window.row(0, folder);
            assert!(
                folder != 0 || row.height() > MIN_ROW_HEIGHT,
                "the long path did not make its row taller: {row:?}"
            );

            window.click(point(row));
            window.app.take_actions();
            window.click_text("Restore");

            assert_eq!(
                window.app.take_actions(),
                vec![UiAction::ResolveSaveFolders(Some(vec![folder]))],
                "click on the {where_clicked} of the row of folder {folder} at {row:?}"
            );
        }
    }
}

#[test]
fn in_the_smallest_window_the_folder_choice_keeps_restore_and_cancel_in_sight_and_working() {
    let folders = [NO_SPACE_FOLDER, WINDOWS_FOLDER, SPACED_FOLDER];
    // Every group comes with a suggestion, so Restore is ready without scrolling.
    let suggested_choice = || {
        let mut status = folder_choice(&folders, 3);
        if let AppStatus::ChooseSaveFolders { groups, .. } = &mut status {
            for group in groups {
                group.suggested_folder = Some(0);
            }
        }
        status
    };
    for (language, restore, cancel) in [
        (Language::English, "Restore", "Cancel"),
        (Language::Spanish, "Restaurar", "Cancelar"),
    ] {
        for (label, expected) in [
            (restore, UiAction::ResolveSaveFolders(Some(vec![0, 0, 0]))),
            (cancel, UiAction::ResolveSaveFolders(None)),
        ] {
            let mut window = Window::new(suggested_choice(), MIN_WINDOW, language);
            window.settle(0, folders.len());
            // A button below the bottom of the window is not painted at all.
            let rect = window.settle_text(label).unwrap_or_else(|| {
                panic!("{language:?}: `{label}` is not painted inside the {MIN_WINDOW:?} window")
            });
            assert!(
                MIN_WINDOW.contains_rect(rect),
                "{language:?}: `{label}` at {rect:?} leaves the {MIN_WINDOW:?} window"
            );
            window.app.take_actions();

            window.click(rect.center());

            assert_eq!(
                window.app.take_actions(),
                vec![expected],
                "{language:?}: `{label}` answers in the smallest window"
            );
        }
    }
}
