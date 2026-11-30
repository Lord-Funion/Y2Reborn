//! Data shared by the native client and the Reborn interface.
use serde::{Deserialize, Serialize};

pub const QUALITIES: [u32; 3] = [240, 360, 480];

#[derive(Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct Settings {
    pub api_url: String,
    pub token: String,
    pub quality: u32,
    pub delete_after_playback: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            api_url: String::new(),
            token: String::new(),
            quality: 360,
            delete_after_playback: true,
        }
    }
}

impl Settings {
    pub fn valid_url(value: &str) -> bool {
        let Some(host) = value
            .strip_prefix("https://")
            .and_then(|v| v.strip_suffix("/y2tube"))
        else {
            return false;
        };
        let (domain, port) = host.split_once(':').unwrap_or((host, "443"));
        !domain.is_empty()
            && domain.len() <= 253
            && domain.split('.').all(|label| {
                (1..=63).contains(&label.len())
                    && !label.starts_with('-')
                    && !label.ends_with('-')
                    && label
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            })
            && port.parse::<u16>().is_ok_and(|p| p > 0)
    }

    pub fn paired(&self) -> bool {
        (43..=128).contains(&self.token.len()) && self.token.bytes().all(id_byte)
    }

    pub fn cycle_quality(&mut self) {
        self.quality = match self.quality {
            240 => 360,
            360 => 480,
            _ => 240,
        };
    }
}

fn id_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')
}

pub fn valid_id(value: &str) -> bool {
    value.len() == 11 && value.bytes().all(id_byte)
}

pub fn video_id(input: &str) -> Option<&str> {
    let input = input.trim();
    if valid_id(input) {
        return Some(input);
    }
    let input = input
        .strip_prefix("https://")
        .or_else(|| input.strip_prefix("http://"))?;
    let (host, rest) = input.split_once('/')?;
    let path = rest.split('#').next()?;
    let (path, query) = path.split_once('?').unwrap_or((path, ""));
    let id = match (host, path) {
        ("youtu.be", id) => id,
        ("youtube.com" | "www.youtube.com" | "m.youtube.com", "watch") => {
            query.split('&').find_map(|part| part.strip_prefix("v="))?
        }
        ("youtube.com" | "www.youtube.com" | "m.youtube.com", path) => path
            .strip_prefix("shorts/")
            .or_else(|| path.strip_prefix("embed/"))?,
        _ => return None,
    };
    valid_id(id).then_some(id)
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct Video {
    pub id: String,
    pub title: String,
    pub channel: String,
    pub duration: u64,
    pub thumbnail: bool,
    pub qualities: Vec<u32>,
}

impl Video {
    pub fn valid(&self) -> bool {
        valid_id(&self.id)
            && (1..=720).contains(&self.title.len())
            && (1..=480).contains(&self.channel.len())
            && (1..=6 * 3600).contains(&self.duration)
            && (1..=3).contains(&self.qualities.len())
            && self.qualities.iter().all(|h| QUALITIES.contains(h))
    }

    pub fn quality(&self, preferred: u32) -> u32 {
        self.qualities
            .iter()
            .copied()
            .filter(|height| *height <= preferred)
            .max()
            .or_else(|| self.qualities.iter().copied().min())
            .unwrap_or(360)
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct Media {
    pub video: Video,
    pub bytes: u64,
    pub height: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    Open,
    Search(String),
    Lookup(String),
    Download(Video),
    Cancel(String),
    Play(String),
    Delete(String),
    CycleQuality,
    ToggleDelete,
    SetServer(String),
}

#[derive(Default)]
pub struct View {
    pub results: Vec<Video>,
    pub selected: Option<Video>,
    pub library: Vec<Media>,
    pub queue: Vec<(String, String, String)>,
    pub thumbnails: Vec<(String, u64)>,
    pub status: Option<String>,
    pub api_url: String,
    pub paired: bool,
    pub quality: u32,
    pub delete_after_playback: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn youtube_links_accept_only_exact_hosts_and_ids() {
        let id = "2nZh1Ub_MPs";
        for input in [
            id.to_string(),
            format!("https://www.youtube.com/watch?t=3&v={id}&list=other"),
            format!("https://youtu.be/{id}?si=ignored"),
            format!("https://m.youtube.com/shorts/{id}"),
        ] {
            assert_eq!(video_id(&input), Some(id));
        }
        assert_eq!(
            video_id("https://youtube.com.bad.test/watch?v=2nZh1Ub_MPs"),
            None
        );
        assert_eq!(video_id("https://youtu.be/../../2nZh1Ub_MPs"), None);
        assert_eq!(video_id("https://youtu.be@evil.test/2nZh1Ub_MPs"), None);
    }

    #[test]
    fn bearer_destinations_are_https_api_bases() {
        assert!(Settings::valid_url("https://media.example.net:8443/y2tube"));
        for value in [
            "http://example.net/y2tube",
            "https://example.net@evil.net/y2tube",
            "https://example.net/?q=/y2tube",
            "https://example.net/y2tube\n",
        ] {
            assert!(!Settings::valid_url(value));
        }
    }
}
