//! Files owned by Y2Tube, stored in a private directory separate from the music library.
use crate::types::{valid_id, QUALITIES};
use crate::{Media, Settings};
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

pub const FILE_LIMIT: u64 = 64 * 1024 * 1024;
pub const SHELF_LIMIT: u64 = 256 * 1024 * 1024;
const INDEX_LIMIT: usize = 256;
const RECORD_LIMIT: u64 = 8192;

#[derive(Clone)]
pub struct Shelf {
    pub root: PathBuf,
}

impl Shelf {
    pub fn open(root: PathBuf) -> io::Result<Self> {
        create_owned_dir(&root)?;
        create_owned_dir(&root.join("media"))?;
        Ok(Self { root })
    }

    pub fn read_settings(&self) -> io::Result<Settings> {
        let path = self.root.join("settings.json");
        match read_bounded(&path, RECORD_LIMIT) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(io::Error::other),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Settings::default()),
            Err(e) => Err(e),
        }
    }

    pub fn save_settings(&self, settings: &Settings) -> io::Result<()> {
        let bytes = serde_json::to_vec_pretty(settings).map_err(io::Error::other)?;
        write_atomic(&self.root.join("settings.json"), &bytes)
    }

    pub fn path(&self, id: &str, extension: &str) -> io::Result<PathBuf> {
        if !valid_id(id) || !matches!(extension, "mp4" | "part" | "json") {
            return Err(io::Error::other("Invalid media identifier"));
        }
        Ok(self.root.join("media").join(format!("{id}.{extension}")))
    }

    pub fn recover(&self) -> io::Result<()> {
        for entry in fs::read_dir(&self.root)? {
            let entry = entry?;
            let name = entry.file_name();
            if entry.file_type()?.is_file() && name.to_str().is_some_and(is_staged_response) {
                fs::remove_file(entry.path())?;
            }
        }
        for entry in fs::read_dir(self.root.join("media"))? {
            let entry = entry?;
            let path = entry.path();
            let stem = path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .unwrap_or("");
            if !entry.file_type()?.is_file() || !valid_id(stem) {
                continue;
            }
            match path.extension().and_then(|ext| ext.to_str()) {
                Some("part") => fs::remove_file(path)?,
                Some("json") if !self.path(stem, "mp4")?.exists() => fs::remove_file(path)?,
                _ => {}
            }
        }
        Ok(())
    }

    pub fn list(&self) -> io::Result<Vec<Media>> {
        let mut items = Vec::new();
        for entry in fs::read_dir(self.root.join("media"))? {
            let entry = entry?;
            let path = entry.path();
            if path.extension().is_some_and(|v| v == "json") {
                if let Some(record) = self.read_item(&path) {
                    items.push(record);
                    if items.len() == INDEX_LIMIT {
                        break;
                    }
                }
            }
        }
        items.sort_by(|a, b| {
            a.video
                .title
                .cmp(&b.video.title)
                .then(a.video.id.cmp(&b.video.id))
        });
        Ok(items)
    }

    fn read_item(&self, path: &Path) -> Option<Media> {
        let record: Media = serde_json::from_slice(&read_bounded(path, RECORD_LIMIT).ok()?).ok()?;
        if !record.video.valid()
            || !QUALITIES.contains(&record.height)
            || path.file_stem()?.to_str()? != record.video.id
            || record.bytes > FILE_LIMIT
        {
            return None;
        }
        let media = self.path(&record.video.id, "mp4").ok()?;
        let meta = fs::symlink_metadata(media).ok()?;
        (meta.is_file() && record.bytes == meta.len() && record.bytes > 0).then_some(record)
    }

    pub fn room(&self) -> io::Result<u64> {
        let items = self.list()?;
        if items.len() == INDEX_LIMIT {
            return Ok(0);
        }
        let used = items.iter().map(|item| item.bytes).sum::<u64>();
        Ok(SHELF_LIMIT.saturating_sub(used).min(FILE_LIMIT))
    }

    pub fn commit(&self, item: &Media) -> io::Result<()> {
        let id = &item.video.id;
        let video = self.path(id, "mp4")?;
        let part = self.path(id, "part")?;
        let record = self.path(id, "json")?;
        if video.symlink_metadata().is_ok()
            || !item.video.valid()
            || !QUALITIES.contains(&item.height)
            || item.bytes > self.room()?
        {
            return Err(io::Error::other("Video cannot be added to the library"));
        }
        let mut file = OpenOptions::new().read(true).write(true).open(&part)?;
        let mut header = [0u8; 12];
        file.read_exact(&mut header)?;
        if &header[4..8] != b"ftyp" || file.metadata()?.len() != item.bytes {
            return Err(io::Error::other("Incomplete MP4"));
        }
        file.sync_all()?;
        write_atomic(
            &record,
            &serde_json::to_vec(item).map_err(io::Error::other)?,
        )?;
        if let Err(error) = fs::rename(&part, &video) {
            let _ = fs::remove_file(record);
            return Err(error);
        }
        sync_dir(&self.root.join("media"))
    }

    pub fn delete(&self, id: &str) -> io::Result<()> {
        let record = self.path(id, "json")?;
        if self.read_item(&record).is_none() {
            return Err(io::Error::other("Video is absent from the Y2Tube library"));
        }
        fs::remove_file(self.path(id, "mp4")?)?;
        fs::remove_file(record)?;
        sync_dir(&self.root.join("media"))
    }
}

fn is_staged_response(name: &str) -> bool {
    name.strip_prefix("reply-")
        .and_then(|value| value.strip_suffix(".tmp"))
        .and_then(|value| value.split_once('-'))
        .is_some_and(|(pid, index)| pid.parse::<u32>().is_ok() && index.parse::<u64>().is_ok())
}

fn create_owned_dir(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    let result = {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new().mode(0o700).create(path)
    };
    #[cfg(not(unix))]
    let result = fs::create_dir(path);
    if let Err(error) = result {
        if error.kind() != io::ErrorKind::AlreadyExists {
            return Err(error);
        }
    }
    if !path.symlink_metadata()?.is_dir() {
        return Err(io::Error::other(
            "Y2Tube storage is not a private directory",
        ));
    }
    Ok(())
}

pub(crate) fn private_file(path: &Path) -> io::Result<fs::File> {
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.write(true).create_new(true).open(path)
}

pub(crate) fn read_bounded(path: &Path, limit: u64) -> io::Result<Vec<u8>> {
    let meta = path.symlink_metadata()?;
    if !meta.is_file() || meta.len() > limit {
        return Err(io::Error::other("Invalid Y2Tube file"));
    }
    let mut bytes = Vec::new();
    fs::File::open(path)?
        .take(limit + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(io::Error::other("Y2Tube file exceeds its size limit"));
    }
    Ok(bytes)
}

fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let temporary = path.with_extension("new");
    if let Err(e) = fs::remove_file(&temporary) {
        if e.kind() != io::ErrorKind::NotFound {
            return Err(e);
        }
    }
    let mut file = private_file(&temporary)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    fs::rename(temporary, path)?;
    sync_dir(
        path.parent()
            .ok_or_else(|| io::Error::other("Invalid shelf path"))?,
    )
}

fn sync_dir(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    fs::File::open(path)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Video;

    fn fixture(tag: &str) -> Shelf {
        let root = std::env::temp_dir().join(format!("y2tube-{tag}-{}", std::process::id()));
        Shelf::open(root).unwrap()
    }

    #[test]
    fn settings_survive_reopening() {
        let shelf = fixture("settings");
        let settings = Settings {
            api_url: "https://videos.example.test/y2tube".into(),
            quality: 240,
            delete_after_playback: false,
            ..Settings::default()
        };
        shelf.save_settings(&settings).unwrap();
        let restarted = Shelf::open(shelf.root.clone())
            .unwrap()
            .read_settings()
            .unwrap();
        assert_eq!(restarted.quality, 240);
        assert_eq!(restarted.api_url, settings.api_url);
        assert!(!restarted.delete_after_playback);
        fs::remove_dir_all(shelf.root).unwrap();
    }

    #[test]
    fn interrupted_media_never_enters_the_shelf() {
        let shelf = fixture("media");
        let id = "test0000001";
        let temporary = shelf.path(id, "part").unwrap();
        let kept = shelf.root.join("media/unrelated.mp4");
        fs::write(&kept, b"unrelated").unwrap();
        fs::write(&temporary, b"partial").unwrap();
        fs::write(shelf.root.join("reply-99-0.tmp"), b"response").unwrap();
        assert!(shelf.list().unwrap().is_empty());
        shelf.recover().unwrap();
        assert!(!temporary.exists());
        assert!(!shelf.root.join("reply-99-0.tmp").exists());
        assert!(kept.is_file());

        let bytes = b"\0\0\0\x18ftypisom";
        fs::write(&temporary, bytes).unwrap();
        let record = Media {
            video: Video {
                id: id.into(),
                title: "Test".into(),
                channel: "Test".into(),
                duration: 3,
                thumbnail: false,
                qualities: vec![360],
            },
            bytes: bytes.len() as u64,
            height: 360,
        };
        shelf.commit(&record).unwrap();
        assert_eq!(shelf.list().unwrap(), [record]);
        assert!(shelf.delete("../elsewhere").is_err());
        shelf.delete(id).unwrap();
        assert!(shelf.list().unwrap().is_empty());
        assert!(kept.is_file());
        fs::remove_dir_all(shelf.root).unwrap();
    }
}
