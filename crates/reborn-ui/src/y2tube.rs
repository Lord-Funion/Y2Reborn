//! Y2Tube screens use Reborn's rows, keyboard, focus, and status bar.
use crate::{canvas::Canvas, components, keyboard, pages::Page, Item, RowKind, Ui};
use reborn_core::{y2tube, AppModel, Effect, Screen};

fn item(label: &str, key: &str, note: impl Into<String>) -> Item {
    Item::new(label, key).with_secondary(note)
}

fn duration(seconds: u64) -> String {
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

fn video_row(video: &y2tube::Video, prefix: &str) -> Item {
    item(
        &video.title,
        &format!("{prefix}:{}", video.id),
        format!("{} · {}", video.channel, duration(video.duration)),
    )
}

pub(crate) fn page(ui: &Ui, m: &AppModel) -> Page {
    let view = &ui.y2tube;
    let rows = match m.navigation.filter.as_str() {
        "results" => view
            .results
            .iter()
            .map(|v| video_row(v, "lookup"))
            .collect(),
        "info" => view.selected.as_ref().map_or_else(Vec::new, |video| {
            let mut rows = vec![video_row(video, "summary")];
            if let Some(local) = view.library.iter().find(|item| item.video.id == video.id) {
                rows.push(item("Play offline", "play", format!("{}p", local.height)));
                rows.push(item("Delete video…", "confirm-delete", ""));
            } else {
                rows.push(item(
                    "Download",
                    "download",
                    format!("Up to {}p", video.quality(view.quality)),
                ));
            }
            rows
        }),
        "confirm-delete" => vec![
            item("Delete this downloaded video", "delete", ""),
            item("Cancel", "back", ""),
        ],
        "library" => view
            .library
            .iter()
            .map(|v| video_row(&v.video, "local"))
            .collect(),
        "queue" => view
            .queue
            .iter()
            .map(|(id, title, progress)| {
                item(
                    title,
                    &format!("cancel:{id}"),
                    format!("{progress} · Select to cancel"),
                )
            })
            .collect(),
        "settings" => vec![
            item("API server", "server", &view.api_url),
            item("Preferred quality", "quality", format!("{}p", view.quality)),
            item("Delete after playback", "auto-delete", "")
                .with_kind(RowKind::Toggle(view.delete_after_playback)),
        ],
        _ => {
            let bytes = view.library.iter().map(|v| v.bytes).sum::<u64>();
            vec![
                item("Search videos", "search", ""),
                item("YouTube ID or URL", "id", ""),
                item("Download Queue", "queue", view.queue.len().to_string()),
                item(
                    "Downloaded Videos",
                    "library",
                    format!("{:.1} / 256 MiB", bytes as f64 / 1048576.),
                ),
                item(
                    "Settings",
                    "settings",
                    if view.paired { "" } else { "Pairing required" },
                ),
            ]
        }
    };
    let empty = match m.navigation.filter.as_str() {
        "results" if rows.is_empty() => Some("No videos found"),
        "queue" if rows.is_empty() => Some("Queue is empty"),
        "library" if rows.is_empty() => Some("No downloaded videos"),
        _ => None,
    };
    Page {
        rows,
        status: view.status.clone().or_else(|| empty.map(str::to_owned)),
        ..Page::default()
    }
}

pub(crate) fn title(m: &AppModel) -> String {
    match m.navigation.filter.as_str() {
        "results" => "Video Search",
        "info" => "Video Information",
        "library" => "Downloaded Videos",
        "queue" => "Download Queue",
        "settings" => "Y2Tube Settings",
        "confirm-delete" => "Delete Video?",
        _ => "Y2Tube",
    }
    .into()
}

pub(crate) fn draw(c: &mut Canvas, ui: &Ui, m: &AppModel, interactive: bool) {
    components::status_bar(c, ui, m, &title(m), true);
    let page = page(ui, m);
    let focus = m.navigation.focus.min(page.rows.len().saturating_sub(1));
    crate::views_settings::group_page(c, ui, m, &page, focus, interactive, 38.);
    if m.navigation.filter != "info" {
        return;
    }
    let Some(video) = &ui.y2tube.selected else {
        return;
    };
    let Some((_, key)) = ui.y2tube.thumbnails.iter().find(|(id, _)| *id == video.id) else {
        return;
    };
    if ui.thumb_resident(*key) {
        c.draw.push(reborn_graphics::Quad {
            tex: reborn_graphics::Tex::Thumb(*key),
            ..reborn_graphics::Quad::rect(208., 226., 64., 64., crate::theme::color::TEXT)
        });
    }
}

impl Ui {
    pub(crate) fn select_y2tube(&mut self, m: &mut AppModel, key: &str) -> Effect {
        use y2tube::Action;
        let action = match key {
            "y2tube_open" => {
                Self::go(m, Screen::Y2Tube, "");
                Action::Open
            }
            "library" | "queue" | "settings" | "confirm-delete" => {
                Self::go(m, Screen::Y2Tube, key);
                return Effect::None;
            }
            "search" | "id" | "server" => {
                self.keyboard = Some(keyboard::Keyboard::new(
                    keyboard::Purpose::Y2TubeText(key.to_owned()),
                    if key == "server" {
                        self.y2tube.api_url.as_str()
                    } else {
                        ""
                    },
                ));
                return Effect::None;
            }
            "download" | "delete" | "play" => {
                let Some(video) = self.y2tube.selected.clone() else {
                    return Effect::None;
                };
                match key {
                    "download" => Action::Download(video),
                    "delete" => {
                        Self::back(m);
                        Self::back(m);
                        Action::Delete(video.id)
                    }
                    _ => {
                        Self::go(m, Screen::NowPlaying, "");
                        Action::Play(video.id)
                    }
                }
            }
            "quality" => Action::CycleQuality,
            "auto-delete" => Action::ToggleDelete,
            _ if key.starts_with("lookup:") => {
                let id = key.trim_start_matches("lookup:");
                self.y2tube.selected = self.y2tube.results.iter().find(|v| v.id == id).cloned();
                Self::go(m, Screen::Y2Tube, "info");
                return Effect::None;
            }
            _ if key.starts_with("local:") => {
                let id = key.trim_start_matches("local:");
                self.y2tube.selected = self
                    .y2tube
                    .library
                    .iter()
                    .find(|m| m.video.id == id)
                    .map(|m| m.video.clone());
                Self::go(m, Screen::Y2Tube, "info");
                return Effect::None;
            }
            _ if key.starts_with("cancel:") => {
                Action::Cancel(key.trim_start_matches("cancel:").into())
            }
            _ => return Effect::None,
        };
        Effect::Y2Tube(action)
    }

    pub(crate) fn submit_y2tube(&mut self, m: &mut AppModel, input: &str, value: String) -> Effect {
        self.keyboard = None;
        self.y2tube.status = None;
        let action = match input {
            "server" => y2tube::Action::SetServer(value),
            "search" if !value.is_empty() => {
                Self::go(m, Screen::Y2Tube, "results");
                self.y2tube.results.clear();
                y2tube::Action::Search(value)
            }
            "id" => {
                let Some(id) = y2tube::video_id(&value) else {
                    self.flash("Enter a valid YouTube ID or URL");
                    return Effect::None;
                };
                Self::go(m, Screen::Y2Tube, "info");
                self.y2tube.selected = None;
                y2tube::Action::Lookup(id.to_owned())
            }
            _ => return Effect::None,
        };
        Effect::Y2Tube(action)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn home_opens_y2tube_and_keeps_its_native_navigation() {
        let mut ui = Ui {
            y2tube_visible: true,
            ..Ui::default()
        };
        let mut model = AppModel::default();
        assert!(ui
            .rows(&model, &[])
            .iter()
            .any(|item| item.key == "y2tube_open"));
        assert_eq!(
            ui.select_row(&mut model, &[], "y2tube_open"),
            Effect::Y2Tube(y2tube::Action::Open)
        );
        assert_eq!(model.screen, Screen::Y2Tube);
        assert_eq!(ui.select_row(&mut model, &[], "library"), Effect::None);
        assert_eq!(title(&model), "Downloaded Videos");
        Ui::back(&mut model);
        assert_eq!(title(&model), "Y2Tube");
        Ui::back(&mut model);
        assert_eq!(model.screen, Screen::Home);
    }
}
