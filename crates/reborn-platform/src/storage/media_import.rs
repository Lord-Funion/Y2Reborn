//! Atomically publish completed SDK uploads on a pinned internal media mount.
use super::descriptor_mount;
use reborn_core::{MediaSource, Source};
use rustix::fs::{self as posix, AtFlags, Mode, OFlags, RenameFlags};
use std::{
    fs::{self, File, Metadata},
    io::{self, Read, Seek, SeekFrom},
    os::{fd::AsRawFd, unix::fs::MetadataExt},
    path::{Path, PathBuf},
};
use y2p_contract::media_sdk::{valid_id, Error};

pub const DIRECTORY: &str = "Imports";
const STAGING: &str = ".y2-media-sdk-upload";
const MAX_FILES: usize = 64;
const MAX_TOTAL_BYTES: u64 = 1024 * 1024 * 1024;

pub fn filename(uid: u32, id: &str) -> Result<String, Error> {
    if !valid_id(id) {
        return Err(Error::InvalidId);
    }
    Ok(format!("{uid}-{id}.mp4"))
}

pub struct Imports {
    source: Source,
    root: File,
    dir: File,
}

impl Imports {
    pub fn open(source: Source, create: bool) -> Result<Option<Self>, Error> {
        if !source.online || source.kind != MediaSource::Internal {
            return Err(Error::StorageUnavailable);
        }
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let root = File::from(
            posix::open(&source.root, flags, Mode::empty())
                .map_err(|_| Error::StorageUnavailable)?,
        );
        if source
            .mount_id
            .is_some_and(|mount| descriptor_mount(&root).ok() != Some(mount))
        {
            return Err(Error::StorageUnavailable);
        }
        if create {
            match posix::mkdirat(&root, DIRECTORY, Mode::from_bits_truncate(0o755)) {
                Ok(()) | Err(rustix::io::Errno::EXIST) => {}
                Err(e) => return Err(storage_error(e)),
            }
        }
        let dir = match posix::openat(&root, DIRECTORY, flags, Mode::empty()) {
            Ok(dir) => File::from(dir),
            Err(rustix::io::Errno::NOENT) if !create => return Ok(None),
            Err(_) => return Err(Error::StorageUnavailable),
        };
        let root_meta = root.metadata().map_err(|_| Error::Io)?;
        let dir_meta = dir.metadata().map_err(|_| Error::Io)?;
        if !same_mount(&root, &dir)?
            || dir_meta.uid() != root_meta.uid()
            || (dir_meta.mode() & 0o022) != 0
        {
            return Err(Error::StorageUnavailable);
        }
        Ok(Some(Self { source, root, dir }))
    }

    pub fn path(&self, file: &str) -> PathBuf {
        self.source.root.join(DIRECTORY).join(file)
    }

    pub fn metadata(&self, file: &str) -> Result<Option<Metadata>, Error> {
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let fd = match posix::openat(&self.dir, file, flags, Mode::empty()) {
            Ok(fd) => File::from(fd),
            Err(rustix::io::Errno::NOENT) => return Ok(None),
            Err(_) => return Err(Error::StorageUnavailable),
        };
        let meta = fd.metadata().map_err(|_| Error::Io)?;
        if !meta.is_file() || !same_mount(&self.dir, &fd)? {
            return Err(Error::StorageUnavailable);
        }
        Ok(Some(meta))
    }

    fn verify_current(&self) -> Result<(), Error> {
        let current = Self::open(self.source.clone(), false)?.ok_or(Error::StorageUnavailable)?;
        if !same_directory(&self.root, &current.root)? || !same_directory(&self.dir, &current.dir)?
        {
            return Err(Error::StorageUnavailable);
        }
        Ok(())
    }

    fn check_capacity(&self, bytes: u64) -> Result<(), Error> {
        let space = posix::fstatvfs(&self.dir).map_err(storage_error)?;
        let total = space.f_blocks.saturating_mul(space.f_frsize);
        let free = space.f_bavail.saturating_mul(space.f_frsize);
        if free.saturating_sub(bytes) < (96 * 1024 * 1024).max(total / 10) {
            return Err(Error::StorageFull);
        }
        let entries = fs::read_dir(fd_path(&self.dir)).map_err(|_| Error::Io)?;
        let mut used = 0u64;
        for (count, entry) in entries.enumerate() {
            let entry = entry.map_err(|_| Error::Io)?;
            if count >= MAX_FILES {
                return Err(Error::StorageFull);
            }
            if entry.file_type().map_err(|_| Error::Io)?.is_file() {
                used = used.saturating_add(entry.metadata().map_err(|_| Error::Io)?.len());
            }
        }
        if used.saturating_add(bytes) > MAX_TOTAL_BYTES {
            return Err(Error::StorageFull);
        }
        Ok(())
    }

    pub fn stage(&self, name: &str, bytes: u64) -> Result<Upload<'_>, Error> {
        match posix::statat(&self.dir, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(_) => return Err(Error::Exists),
            Err(rustix::io::Errno::NOENT) => {}
            Err(e) => return Err(storage_error(e)),
        }
        // One broker owns this reserved name. A restart may leave an unindexed partial.
        match posix::unlinkat(&self.dir, STAGING, AtFlags::empty()) {
            Ok(()) | Err(rustix::io::Errno::NOENT) => {}
            Err(e) => return Err(storage_error(e)),
        }
        self.check_capacity(bytes)?;
        let flags =
            OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let file = posix::openat(&self.dir, STAGING, flags, Mode::from_bits_truncate(0o644))
            .map_err(storage_error)?;
        Ok(Upload {
            store: self,
            file: File::from(file),
            published: false,
        })
    }
}

fn fd_path(file: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

fn same_mount(a: &File, b: &File) -> Result<bool, Error> {
    let mount = |file| descriptor_mount(file).map_err(|_| Error::StorageUnavailable);
    Ok(mount(a)? == mount(b)?)
}

fn same_directory(a: &File, b: &File) -> Result<bool, Error> {
    let identity = |file: &File| file.metadata().map(|m| (m.dev(), m.ino()));
    Ok(same_mount(a, b)?
        && identity(a).map_err(|_| Error::Io)? == identity(b).map_err(|_| Error::Io)?)
}

fn storage_error(error: rustix::io::Errno) -> Error {
    match error {
        rustix::io::Errno::NOSPC | rustix::io::Errno::DQUOT => Error::StorageFull,
        rustix::io::Errno::ROFS => Error::StorageUnavailable,
        rustix::io::Errno::EXIST => Error::Exists,
        _ => Error::Io,
    }
}

pub struct Upload<'a> {
    store: &'a Imports,
    file: File,
    published: bool,
}

impl Upload<'_> {
    pub fn receive(
        &mut self,
        reader: &mut impl Read,
        length: u64,
        probe: impl FnOnce(&Path) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let mut payload = reader.take(length);
        let copied = io::copy(&mut payload, &mut self.file).map_err(|e| {
            e.raw_os_error().map_or(Error::Incomplete, |n| {
                match storage_error(rustix::io::Errno::from_raw_os_error(n)) {
                    Error::Io => Error::Incomplete,
                    error => error,
                }
            })
        })?;
        if copied != length || reader.read(&mut [0]).map_err(|_| Error::Incomplete)? != 0 {
            return Err(Error::Incomplete);
        }
        self.file.sync_all().map_err(|_| Error::Io)?;
        if !complete_mp4(&mut self.file, length).map_err(|_| Error::UnsupportedMedia)? {
            return Err(Error::UnsupportedMedia);
        }
        probe(&fd_path(&self.file))
    }

    pub fn publish(mut self, name: &str) -> Result<(), Error> {
        self.store.verify_current()?;
        let dir = &self.store.dir;
        let staged = self
            .store
            .metadata(STAGING)?
            .ok_or(Error::StorageUnavailable)?;
        let current = self.file.metadata().map_err(|_| Error::Io)?;
        if staged.ino() != current.ino() || staged.dev() != current.dev() {
            return Err(Error::StorageUnavailable);
        }
        posix::renameat_with(dir, STAGING, dir, name, RenameFlags::NOREPLACE)
            .map_err(storage_error)?;
        self.published = true;
        dir.sync_all().map_err(|_| Error::Io)
    }
}

impl Drop for Upload<'_> {
    fn drop(&mut self) {
        if !self.published {
            let _ = posix::unlinkat(&self.store.dir, STAGING, AtFlags::empty());
        }
    }
}

// A fast-start MP4 can report good metadata even if its final media box was cut short.
fn complete_mp4(file: &mut File, length: u64) -> io::Result<bool> {
    let (mut offset, mut movie, mut media) = (0, false, false);
    for _ in 0..1024 {
        if offset == length {
            return Ok(movie && media);
        }
        file.seek(SeekFrom::Start(offset))?;
        let mut header = [0; 8];
        file.read_exact(&mut header)?;
        let tag = [header[4], header[5], header[6], header[7]];
        if offset == 0 && &tag != b"ftyp" {
            return Ok(false);
        }
        let (size, min) = match u32::from_be_bytes([header[0], header[1], header[2], header[3]]) {
            1 => {
                file.read_exact(&mut header)?;
                (u64::from_be_bytes(header), 16)
            }
            0 => return Ok(false),
            size => (u64::from(size), 8),
        };
        if size < min || size > length - offset {
            return Ok(false);
        }
        movie |= &tag == b"moov" && size > min;
        media |= &tag == b"mdat" && size > min;
        offset += size;
    }
    Ok(false)
}
