//! Native catalog client and offline shelf. Reborn supplies the interface and playback.

pub mod api;
pub mod shelf;
mod types;

pub use types::{video_id, Action, Media, Settings, Video, View};
