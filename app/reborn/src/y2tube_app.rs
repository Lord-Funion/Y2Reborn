//! Reborn's Y2Tube worker, presentation updates and playback ownership.
use crate::Runtime;
use reborn_core::{y2tube, PlaybackState, Screen, Track};
use reborn_platform::{storage::file_released, y2tube_http};
use std::collections::{HashSet, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, Receiver};
use std::sync::Arc;
use std::time::{Duration, Instant};
use y2tube::{api::Client, shelf::Shelf, Action, Media, Settings, Video};

type SearchResult = Result<Vec<Video>, String>;
type Thumbnail = (String, Option<Vec<u8>>);

enum Transfer {
    Progress(String),
    Done(Result<Media, String>),
}

struct Active {
    video: Video,
    cancel: Arc<AtomicBool>,
    messages: Receiver<Transfer>,
    progress: String,
}

#[derive(Default)]
struct Service {
    shelf: Option<Shelf>,
    settings: Settings,
    queue: VecDeque<Video>,
    active: Option<Active>,
    lookup: Option<(bool, Receiver<SearchResult>)>,
    thumbnail: Option<Receiver<Thumbnail>>,
    unavailable_thumbs: HashSet<String>,
    deletion: Option<(String, Instant)>,
}

thread_local! {
    static SERVICE: std::cell::RefCell<Service> = std::cell::RefCell::default();
}

/// Only an owner-provisioned settings file enables the Home entry.
pub(crate) fn configured(root: &Path) -> bool {
    let shelf = Shelf {
        root: root.join("y2tube"),
    };
    shelf
        .root
        .symlink_metadata()
        .is_ok_and(|stat| stat.is_dir())
        && shelf
            .read_settings()
            .is_ok_and(|settings| Settings::valid_url(&settings.api_url))
}

impl Runtime {
    pub(crate) fn y2tube_action(&mut self, action: Action) {
        if !self.ui.y2tube_visible {
            return;
        }
        SERVICE.with_borrow_mut(|service| {
            let result = service
                .ensure(self)
                .and_then(|()| service.action(self, action));
            if let Err(message) = result {
                self.ui.flash(&message);
                self.ui.y2tube.status = Some(message);
            }
            self.dirty.mark_render();
        });
    }

    pub(crate) fn y2tube_tick(&mut self) {
        if self.ui.y2tube_visible {
            SERVICE.with_borrow_mut(|service| service.tick(self));
        }
    }

    pub(crate) fn y2tube_finished(&mut self) -> bool {
        if !self.ui.y2tube_visible {
            return false;
        }
        let Some(track) = self
            .model
            .current()
            .filter(|v| v.source_id == "y2tube")
            .cloned()
        else {
            return false;
        };
        SERVICE.with_borrow_mut(|service| {
            if service.ensure(self).is_err()
                || !service.settings.delete_after_playback
                || !self.y2tube_release_picture(track.id)
            {
                return false;
            }
            service.deletion = Some((track.filename, Instant::now() + Duration::from_secs(8)));
            self.model.invalidate();
            self.playback.stop(self.model.generation);
            self.y2tube_forget_current();
            self.checkpoint();
            true
        })
    }

    fn y2tube_forget_current(&mut self) {
        if self.model.queue.len() <= 1 {
            self.model.queue.clear();
            self.model.queue_entry_ids.clear();
            self.model.queue_order.clear();
            self.model.queue_queued.clear();
            self.model.queue_position = 0;
            self.model.set_source("", None);
        } else {
            let old = self.model.queue_position;
            self.model.queue_position = if old + 1 < self.model.queue.len() {
                old + 1
            } else {
                old - 1
            };
            self.model.remove_queue_entry(old);
        }
        self.model.position_ms = 0;
        self.model.playback = PlaybackState::Stopped;
        if self.model.screen == Screen::NowPlaying {
            self.model.screen = Screen::Y2Tube;
            self.model.navigation.filter = "library".into();
            self.model.navigation.modal = None;
            self.model.navigation.focus = 0;
            self.model.navigation.scroll = 0;
        }
        self.dirty.mark_both();
    }
}

impl Service {
    fn ensure(&mut self, rt: &mut Runtime) -> Result<(), String> {
        if self.shelf.is_none() {
            let shelf =
                Shelf::open(rt.root.join("y2tube")).map_err(|_| "Y2Tube storage unavailable")?;
            shelf
                .recover()
                .map_err(|_| "Could not clean interrupted downloads")?;
            self.settings = shelf
                .read_settings()
                .map_err(|_| "Invalid Y2Tube settings file")?;
            self.shelf = Some(shelf);
            self.refresh(rt);
        }
        Ok(())
    }

    fn shelf(&self) -> Result<&Shelf, String> {
        self.shelf
            .as_ref()
            .ok_or_else(|| "Y2Tube storage unavailable".into())
    }

    fn client(&self) -> Result<Client, String> {
        Client::new(
            self.settings.clone(),
            self.shelf()?.clone(),
            y2tube_http::send,
        )
    }

    fn action(&mut self, rt: &mut Runtime, action: Action) -> Result<(), String> {
        rt.ui.y2tube.status = None;
        match action {
            Action::Open => self.refresh(rt),
            Action::Search(query) => self.lookup(rt, query, false)?,
            Action::Lookup(id) => self.lookup(rt, id, true)?,
            Action::Download(video) => self.enqueue(rt, video)?,
            Action::Cancel(id) => self.cancel(rt, &id),
            Action::Delete(id) => self.delete(rt, &id)?,
            Action::Play(id) => self.play(rt, &id)?,
            Action::CycleQuality => {
                let mut settings = self.settings.clone();
                settings.cycle_quality();
                self.save(rt, settings)?;
            }
            Action::ToggleDelete => {
                let mut settings = self.settings.clone();
                settings.delete_after_playback = !settings.delete_after_playback;
                self.save(rt, settings)?;
            }
            Action::SetServer(url) => self.set_server(rt, url)?,
        }
        Ok(())
    }

    fn set_server(&mut self, rt: &mut Runtime, url: String) -> Result<(), String> {
        if !Settings::valid_url(&url) {
            return Err("Use an HTTPS URL ending in /y2tube".into());
        }
        if self.active.is_some()
            || !self.queue.is_empty()
            || self.lookup.is_some()
            || self.thumbnail.is_some()
        {
            return Err("Wait for active requests before changing the server".into());
        }
        if self.settings.api_url == url {
            return Ok(());
        }
        let mut settings = self.settings.clone();
        settings.api_url = url;
        settings.token.clear();
        self.save(rt, settings)?;
        self.unavailable_thumbs.clear();
        rt.ui.y2tube.thumbnails.clear();
        rt.ui.y2tube.results.clear();
        rt.ui.y2tube.selected = None;
        rt.ui.y2tube.status = Some("Install a pairing file for this server".into());
        Ok(())
    }

    fn save(&mut self, rt: &mut Runtime, settings: Settings) -> Result<(), String> {
        self.shelf()?
            .save_settings(&settings)
            .map_err(|_| "Could not save Y2Tube settings")?;
        self.settings = settings;
        self.refresh(rt);
        Ok(())
    }

    fn refresh(&self, rt: &mut Runtime) {
        let view = &mut rt.ui.y2tube;
        view.api_url.clone_from(&self.settings.api_url);
        view.paired = self.settings.paired();
        view.quality = self.settings.quality;
        view.delete_after_playback = self.settings.delete_after_playback;
        if let Ok(items) = self
            .shelf()
            .and_then(|s| s.list().map_err(|e| e.to_string()))
        {
            view.library = items;
        }
        self.show_queue(rt);
    }

    fn show_queue(&self, rt: &mut Runtime) {
        let pending = self
            .queue
            .iter()
            .map(|v| (v.id.clone(), v.title.clone(), "Queued".into()));
        rt.ui.y2tube.queue = self
            .active
            .iter()
            .map(|active| {
                (
                    active.video.id.clone(),
                    active.video.title.clone(),
                    active.progress.clone(),
                )
            })
            .chain(pending)
            .collect();
        rt.dirty.mark_render();
    }

    fn lookup(&mut self, rt: &mut Runtime, query: String, single: bool) -> Result<(), String> {
        if self.lookup.is_some() {
            return Err("Wait for the current video request".into());
        }
        let client = self.client()?;
        let (send, recv) = sync_channel(1);
        std::thread::Builder::new()
            .name("y2tube-search".into())
            .spawn(move || {
                let result = if single {
                    client.info(&query).map(|video| vec![video])
                } else {
                    client.search(&query)
                };
                let _ = send.send(result);
            })
            .map_err(|_| "Could not start video search")?;
        self.lookup = Some((single, recv));
        rt.ui.y2tube.status = Some("Loading…".into());
        Ok(())
    }

    fn finish_lookup(&mut self, rt: &mut Runtime) {
        let Some((single, recv)) = &self.lookup else {
            return;
        };
        let result = match recv.try_recv() {
            Ok(result) => result,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                Err("Video request interrupted".into())
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => return,
        };
        let single = *single;
        self.lookup = None;
        rt.ui.y2tube.status = None;
        match result {
            Ok(mut videos) if single => rt.ui.y2tube.selected = videos.pop(),
            Ok(videos) => rt.ui.y2tube.results = videos,
            Err(message) => rt.ui.y2tube.status = Some(message),
        }
        rt.dirty.mark_render();
    }

    fn enqueue(&mut self, rt: &mut Runtime, video: Video) -> Result<(), String> {
        self.client()?;
        if self.queue.len() >= 5 {
            return Err("Y2Tube download queue is full".into());
        }
        if self.queue.iter().any(|v| v.id == video.id)
            || self.active.as_ref().is_some_and(|a| a.video.id == video.id)
            || rt.ui.y2tube.library.iter().any(|v| v.video.id == video.id)
        {
            return Err("Video is already queued or saved".into());
        }
        self.queue.push_back(video);
        rt.ui.flash("Added to Download Queue");
        self.show_queue(rt);
        Ok(())
    }

    fn start_next(&mut self, rt: &mut Runtime) -> Result<(), String> {
        let Some(video) = self.queue.pop_front() else {
            return Ok(());
        };
        let client = self.client()?;
        let quality = video.quality(self.settings.quality);
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let worker_video = video.clone();
        let (send, messages) = sync_channel(8);
        std::thread::Builder::new()
            .name("y2tube-download".into())
            .spawn(move || {
                let result = client.download(worker_video, quality, &worker_cancel, |value| {
                    let _ = send.try_send(Transfer::Progress(value));
                });
                let _ = send.send(Transfer::Done(result));
            })
            .map_err(|_| "Could not start download")?;
        self.active = Some(Active {
            video,
            cancel,
            messages,
            progress: "Starting…".into(),
        });
        self.show_queue(rt);
        Ok(())
    }

    fn update_transfer(&mut self, rt: &mut Runtime) {
        let Some(active) = &mut self.active else {
            return;
        };
        let mut changed = false;
        loop {
            let result = match active.messages.try_recv() {
                Ok(Transfer::Progress(progress)) => {
                    if !active.cancel.load(Ordering::Relaxed) && progress != active.progress {
                        active.progress = progress;
                        changed = true;
                    }
                    continue;
                }
                Ok(Transfer::Done(result)) => result,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    Err("Download interrupted".into())
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    if changed {
                        self.show_queue(rt);
                    }
                    return;
                }
            };
            self.active = None;
            let message = match result {
                Ok(_) => "Video saved for offline playback".into(),
                Err(message) => message,
            };
            rt.ui.flash(&message);
            rt.ui.y2tube.status = Some(message);
            self.refresh(rt);
            return;
        }
    }

    fn cancel(&mut self, rt: &mut Runtime, id: &str) {
        self.queue.retain(|v| v.id != id);
        if let Some(active) = self.active.as_mut().filter(|a| a.video.id == id) {
            active.cancel.store(true, Ordering::Relaxed);
            active.progress = "Cancelling…".into();
        }
        self.show_queue(rt);
    }

    fn play(&self, rt: &mut Runtime, id: &str) -> Result<(), String> {
        let shelf = self.shelf()?;
        let media = shelf
            .list()
            .map_err(|_| "Library unavailable")?
            .into_iter()
            .find(|media| media.video.id == id)
            .ok_or("Offline video is missing")?;
        let path = shelf
            .path(id, "mp4")
            .map_err(|_| "Invalid media identifier")?;
        let track = Track {
            id: ((reborn_core::logo_key(id) >> 1) as i64)
                .saturating_neg()
                .min(-2),
            source_id: "y2tube".into(),
            path,
            filename: id.into(),
            size: media.bytes,
            title: media.video.title,
            artist: media.video.channel,
            duration_ms: media.video.duration * 1000,
            codec: "h264/aac".into(),
            online: true,
            ..Track::default()
        };
        rt.save_book();
        rt.model.replace_queue(vec![track], 0)?;
        rt.model.set_source("Y2Tube", None);
        rt.load()
    }

    fn delete(&self, rt: &mut Runtime, id: &str) -> Result<(), String> {
        let shelf = self.shelf()?;
        let path = shelf.path(id, "mp4").map_err(|_| "Invalid video ID")?;
        if rt.model.current().is_some_and(|v| v.path == path) {
            if rt.model.playback == PlaybackState::Stopped
                && rt.y2tube_release_picture(rt.model.current().map_or(-2, |v| v.id))
            {
                rt.playback.stop(rt.model.generation);
                rt.y2tube_forget_current();
            } else {
                return Err("Play another item before deleting the current video".into());
            }
        }
        if !file_released(&path).unwrap_or(false) {
            return Err("Player still has this video open".into());
        }
        shelf
            .delete(id)
            .map_err(|_| "Could not delete this Y2Tube video")?;
        self.refresh(rt);
        rt.ui.flash("Video deleted");
        Ok(())
    }

    fn finish_delete(&mut self, rt: &mut Runtime) {
        let Some((id, until)) = &self.deletion else {
            return;
        };
        let Ok(shelf) = self.shelf() else { return };
        let Ok(path) = shelf.path(id, "mp4") else {
            return;
        };
        if Instant::now() > *until {
            self.deletion = None;
            rt.ui.flash("Video kept because the player had it open");
        } else if file_released(&path).unwrap_or(false) {
            let deleted = shelf.delete(id).is_ok();
            self.deletion = None;
            self.refresh(rt);
            rt.ui.flash(if deleted {
                "Watched video deleted"
            } else {
                "Could not delete watched video"
            });
        }
    }

    fn tick(&mut self, rt: &mut Runtime) {
        self.finish_lookup(rt);
        self.update_transfer(rt);
        if self.active.is_none() && !self.queue.is_empty() {
            if let Err(message) = self.start_next(rt) {
                rt.ui.flash(&message);
                self.show_queue(rt);
            }
        }
        self.finish_delete(rt);
        self.thumbnails(rt);
    }

    fn thumbnails(&mut self, rt: &mut Runtime) {
        if let Some(recv) = &self.thumbnail {
            match recv.try_recv() {
                Ok((id, pixels)) => {
                    self.thumbnail = None;
                    let key = reborn_core::logo_key(&format!("y2tube/{id}"));
                    if let (Some(pixels), Some(renderer)) = (pixels, rt.graphics.as_mut()) {
                        if renderer.upload_thumb(key, &pixels).is_ok() {
                            rt.ui.y2tube.thumbnails.retain(|(known, _)| known != &id);
                            rt.ui.y2tube.thumbnails.push((id, key));
                            rt.dirty.mark_render();
                            return;
                        }
                    }
                    if self.unavailable_thumbs.len() >= 256 {
                        self.unavailable_thumbs.clear();
                    }
                    self.unavailable_thumbs.insert(id);
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => self.thumbnail = None,
                Err(std::sync::mpsc::TryRecvError::Empty) => return,
            }
        }
        if rt.model.screen != Screen::Y2Tube || rt.model.screen_off || rt.graphics.is_none() {
            return;
        }
        let Some(video) = rt.ui.y2tube.selected.as_ref().filter(|v| v.thumbnail) else {
            return;
        };
        if rt.model.navigation.filter != "info"
            || self.unavailable_thumbs.contains(&video.id)
            || rt.ui.y2tube.thumbnails.iter().any(|(id, key)| {
                id == &video.id && rt.graphics.as_ref().is_some_and(|g| g.thumb_resident(*key))
            })
        {
            return;
        }
        let Ok(client) = self.client() else { return };
        let id = video.id.clone();
        let (send, recv) = sync_channel(1);
        if std::thread::Builder::new()
            .name("y2tube-thumbnail".into())
            .spawn(move || {
                let pixels = client
                    .with_thumbnail(&id, |path| {
                        reborn_media::logo_image(path, reborn_graphics::THUMB_SIZE as u32)
                    })
                    .ok();
                let _ = send.send((id, pixels));
            })
            .is_ok()
        {
            self.thumbnail = Some(recv);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn a_fresh_device_stays_off_until_an_owner_configures_a_server() {
        let root = std::env::temp_dir().join(format!("y2tube-opt-in-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        assert!(!configured(&root));
        assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
        let shelf = Shelf::open(root.join("y2tube")).unwrap();
        shelf.save_settings(&Settings::default()).unwrap();
        assert!(!configured(&root));
        let settings = Settings {
            api_url: "https://media.example.test/y2tube".into(),
            ..Settings::default()
        };
        shelf.save_settings(&settings).unwrap();
        assert!(configured(&root));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn open_player_descriptor_prevents_deletion() {
        let path = std::env::temp_dir().join(format!("y2tube-descriptor-{}", std::process::id()));
        let file = fs::File::create(&path).unwrap();
        assert!(!file_released(&path).unwrap());
        drop(file);
        assert!(file_released(&path).unwrap());
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn an_offline_shelf_video_decodes_and_can_be_removed_after_release() {
        let root = std::env::temp_dir().join(format!("y2tube-offline-{}", std::process::id()));
        let shelf = Shelf::open(root.clone()).unwrap();
        let id = "test0000001";
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../assets/fixtures/film-h264.mp4");
        let size = fs::copy(fixture, shelf.path(id, "part").unwrap()).unwrap();
        let media = Media {
            video: Video {
                id: id.into(),
                title: "Reborn test film".into(),
                channel: "Reborn".into(),
                duration: 3,
                thumbnail: false,
                qualities: vec![360],
            },
            bytes: size,
            height: 360,
        };
        shelf.commit(&media).unwrap();
        let path = shelf.path(id, "mp4").unwrap();
        let mut player = reborn_media::Video::open(&path, 480, 360, false).unwrap();
        assert!(player.next_picture().unwrap().is_some());
        assert!(!file_released(&path).unwrap());
        drop(player);
        assert!(file_released(&path).unwrap());
        shelf.delete(id).unwrap();
        assert!(!path.exists());
        fs::remove_dir_all(root).unwrap();
    }
}
