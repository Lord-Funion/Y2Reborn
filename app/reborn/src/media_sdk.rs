//! Connect the optional media import service to the existing library scanner.
use crate::Runtime;
use reborn_platform::media_sdk::{self, Answer, Ask, Error, Message, Server};
use std::{io, path::Path};

pub(crate) fn start(
    root: &Path,
    headless: bool,
    control: &reborn_control::Server,
) -> io::Result<Option<Server>> {
    let Some(group) = media_sdk::configured_group(&root.join("state/media-sdk.json"))? else {
        return Ok(None);
    };
    let path = if headless {
        root.join("media-sdk/media.sock")
    } else {
        media_sdk::SOCKET.into()
    };
    Server::spawn(&path, group, control.notifier()?, probe).map(Some)
}

fn probe(path: &Path) -> Result<(), Error> {
    let cancel = reborn_media::Cancel::new().map_err(|_| Error::Io)?;
    let media = reborn_media::MediaFile::open(path, cancel).map_err(|_| Error::UnsupportedMedia)?;
    let metadata = &media.metadata;
    if metadata.codec == "h264/aac" && metadata.duration_ms > 0 {
        Ok(())
    } else {
        Err(Error::UnsupportedMedia)
    }
}

pub(crate) fn dispatch(rt: &mut Runtime, message: Message) {
    if message.expired() {
        return;
    }
    let _ = message.reply.try_send(handle(rt, message.ask));
}

fn handle(rt: &mut Runtime, ask: Ask) -> Result<Answer, Error> {
    if rt.sleep_prepared {
        return Err(Error::Busy);
    }
    let source = rt
        .model
        .sources
        .iter()
        .find(|source| source.id == "internal" && source.online)
        .ok_or(Error::StorageUnavailable)?;
    match ask {
        Ask::Source => Ok(Answer::Source(source.clone())),
        Ask::Indexed {
            path,
            bytes,
            modified_ns,
        } => {
            let indexed = rt.model.library.tracks.iter().any(|track| {
                track.source_id == source.id
                    && track.online
                    && track.is_video()
                    && track.path == path
                    && track.size == bytes
                    && track.mtime == modified_ns
            });
            Ok(Answer::Indexed(indexed))
        }
        Ask::Rescan => {
            if rt.model.library.scanning {
                return Err(Error::Busy);
            }
            rt.on_scan_library().map_err(|_| Error::PlayerUnavailable)?;
            Ok(Answer::RescanQueued)
        }
    }
}
