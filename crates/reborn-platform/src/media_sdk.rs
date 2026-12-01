//! Opt-in Unix socket for owner-authorized local video imports.
use crate::storage::media_import::{filename, Imports};
use reborn_core::Source;
use rustix::net::{self, AddressFamily, SocketAddrUnix, SocketFlags, SocketType};
use serde::Deserialize;
use std::{
    fs,
    io::{self, BufRead, BufReader, Read, Write},
    os::unix::{
        fs::{chown, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt},
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{sync_channel, Receiver, SyncSender},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};
pub use y2p_contract::media_sdk::Error;
use y2p_contract::media_sdk::{
    Command, Format, Outcome, Request, Response, State, MAX_FILE_BYTES, MAX_HEADER, VERSION,
};

pub const SOCKET: &str = "/run/y2-media-sdk/media.sock";
const RESCAN_INTERVAL: Duration = Duration::from_secs(15);
const HEADER_TIME: Duration = Duration::from_secs(2);
const UPLOAD_TIME: Duration = Duration::from_secs(60);
type Probe = fn(&Path) -> Result<(), Error>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    group: u32,
}

pub fn configured_group(path: &Path) -> io::Result<Option<u32>> {
    let input = match fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let meta = input.metadata()?;
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("missing config parent"))?;
    let directory = fs::symlink_metadata(parent)?;
    if !directory.is_dir()
        || (directory.mode() & 0o022) != 0
        || !meta.is_file()
        || (meta.mode() & 0o077) != 0
        || meta.uid() != directory.uid()
    {
        return Err(io::Error::other(
            "media SDK settings must be an owner-only regular file",
        ));
    }
    let mut data = Vec::new();
    input.take(MAX_HEADER + 1).read_to_end(&mut data)?;
    if data.len() as u64 > MAX_HEADER {
        return Err(io::Error::other("media SDK settings too large"));
    }
    let config: Config = serde_json::from_slice(&data).map_err(io::Error::other)?;
    Ok(Some(config.group))
}

pub enum Ask {
    Source,
    Indexed {
        path: PathBuf,
        bytes: u64,
        modified_ns: i64,
    },
    Rescan,
}

pub enum Answer {
    Source(Source),
    Indexed(bool),
    RescanQueued,
}

pub struct Message {
    pub ask: Ask,
    pub reply: SyncSender<Result<Answer, Error>>,
    deadline: Instant,
}

impl Message {
    pub fn expired(&self) -> bool {
        Instant::now() >= self.deadline
    }
}

pub struct Server {
    pub requests: Receiver<Message>,
    path: PathBuf,
    closing: Arc<AtomicBool>,
}

impl Server {
    pub fn spawn(path: &Path, group: u32, wake: UnixStream, probe: Probe) -> io::Result<Self> {
        use std::os::unix::fs::DirBuilderExt;
        let dir = path
            .parent()
            .ok_or_else(|| io::Error::other("missing socket parent"))?;
        let base = dir
            .parent()
            .ok_or_else(|| io::Error::other("missing runtime directory"))?;
        let base = fs::symlink_metadata(base)?;
        if !base.is_dir() || (base.mode() & 0o022) != 0 {
            return Err(io::Error::other("unsafe media SDK socket directory"));
        }
        match fs::DirBuilder::new().mode(0o700).create(dir) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
        let parent = fs::symlink_metadata(dir)?;
        if !parent.is_dir() || parent.uid() != base.uid() || (parent.mode() & 0o022) != 0 {
            return Err(io::Error::other("unsafe media SDK socket directory"));
        }
        match fs::symlink_metadata(path) {
            Ok(existing) => {
                if !existing.file_type().is_socket()
                    || existing.uid() != parent.uid()
                    || wake_socket(path) != Err(rustix::io::Errno::CONNREFUSED)
                {
                    return Err(io::Error::other("media SDK socket already in use"));
                }
                fs::remove_file(path)?;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        // The parent blocks connections until the socket's permissions are installed.
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
        let listener = UnixListener::bind(path)?;
        let result = Self::start(listener, path, dir, group, wake, probe);
        if result.is_err() {
            let _ = fs::remove_file(path);
        }
        result
    }

    fn start(
        listener: UnixListener,
        path: &Path,
        dir: &Path,
        group: u32,
        wake: UnixStream,
        probe: Probe,
    ) -> io::Result<Self> {
        chown(path, None, Some(group))?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o660))?;
        chown(dir, None, Some(group))?;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o710))?;
        wake.set_nonblocking(true)?;
        let (send, requests) = sync_channel(1);
        let closing = Arc::new(AtomicBool::new(false));
        let worker = Worker {
            send,
            wake,
            probe,
            last_scan: None,
            closing: closing.clone(),
        };
        thread::Builder::new()
            .name("media-sdk".into())
            .spawn(move || worker.run(listener))?;
        Ok(Self {
            requests,
            path: path.into(),
            closing,
        })
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.closing.store(true, Ordering::Release);
        let _ = wake_socket(&self.path);
        let _ = fs::remove_file(&self.path);
    }
}

fn wake_socket(path: &Path) -> rustix::io::Result<()> {
    let flags = SocketFlags::NONBLOCK | SocketFlags::CLOEXEC;
    let fd = net::socket_with(AddressFamily::UNIX, SocketType::STREAM, flags, None)?;
    net::connect(&fd, &SocketAddrUnix::new(path)?)
}

struct Worker {
    send: SyncSender<Message>,
    wake: UnixStream,
    probe: Probe,
    last_scan: Option<Instant>,
    closing: Arc<AtomicBool>,
}

impl Worker {
    fn run(mut self, listener: UnixListener) {
        crate::lower_thread_priority();
        while let Ok((mut socket, _)) = listener.accept() {
            if self.closing.load(Ordering::Acquire) {
                break;
            }
            let result = self.request(&socket);
            let response = Response::new(result);
            let _ = send_response(&mut socket, &response);
        }
    }

    fn request(&mut self, socket: &UnixStream) -> Result<Outcome, Error> {
        let uid = rustix::net::sockopt::socket_peercred(socket)
            .map_err(|_| Error::InvalidRequest)?
            .uid
            .as_raw();
        let closing = self.closing.clone();
        let mut input = BufReader::new(TimedInput {
            socket,
            closing: &closing,
            until: Instant::now() + HEADER_TIME,
        });
        let mut header = Vec::new();
        (&mut input)
            .take(MAX_HEADER + 1)
            .read_until(b'\n', &mut header)
            .map_err(|_| Error::InvalidRequest)?;
        if header.len() as u64 > MAX_HEADER || header.last() != Some(&b'\n') {
            return Err(Error::InvalidRequest);
        }
        let request: Request =
            serde_json::from_slice(&header).map_err(|_| Error::InvalidRequest)?;
        if request.version != VERSION {
            return Err(Error::UnsupportedVersion);
        }
        match request.command {
            Command::Formats {} => Ok(Outcome::Formats {
                formats: vec![Format::Mp4H264Aac],
                max_bytes: MAX_FILE_BYTES,
            }),
            Command::Import { id, bytes } => {
                input.get_mut().until = Instant::now() + UPLOAD_TIME;
                self.import(uid, &id, bytes, &mut input)
            }
            Command::Status { id } => self.status(uid, &id),
            Command::Rescan {} => self.rescan(),
        }
    }

    fn ask(&self, ask: Ask) -> Result<Answer, Error> {
        let (reply, receive) = sync_channel(1);
        let deadline = Instant::now() + HEADER_TIME;
        self.send
            .try_send(Message {
                ask,
                reply,
                deadline,
            })
            .map_err(|_| Error::Busy)?;
        // A full notifier already has a byte waiting for the main loop.
        let _ = (&self.wake).write(&[1]);
        receive
            .recv_timeout(HEADER_TIME)
            .map_err(|_| Error::PlayerUnavailable)?
    }

    fn store(&self, create: bool) -> Result<Option<Imports>, Error> {
        let Answer::Source(source) = self.ask(Ask::Source)? else {
            return Err(Error::PlayerUnavailable);
        };
        Imports::open(source, create)
    }

    fn import(
        &self,
        uid: u32,
        id: &str,
        bytes: u64,
        input: &mut impl Read,
    ) -> Result<Outcome, Error> {
        let name = filename(uid, id)?;
        if !(1..=MAX_FILE_BYTES).contains(&bytes) {
            return Err(Error::InvalidLength);
        }
        let store = self.store(true)?.ok_or(Error::StorageUnavailable)?;
        let mut upload = store.stage(&name, bytes)?;
        upload.receive(input, bytes, self.probe)?;
        if self.closing.load(Ordering::Acquire) {
            return Err(Error::PlayerUnavailable);
        }
        self.ask(Ask::Source)?;
        upload.publish(&name)?;
        Ok(Outcome::Imported)
    }

    fn status(&self, uid: u32, id: &str) -> Result<Outcome, Error> {
        let name = filename(uid, id)?;
        let missing = Outcome::ImportStatus {
            state: State::Missing,
        };
        let Some(store) = self.store(false)? else {
            return Ok(missing);
        };
        let Some(meta) = store.metadata(&name)? else {
            return Ok(missing);
        };
        let modified_ns = meta
            .mtime()
            .saturating_mul(1_000_000_000)
            .saturating_add(meta.mtime_nsec());
        let Answer::Indexed(indexed) = self.ask(Ask::Indexed {
            path: store.path(&name),
            bytes: meta.len(),
            modified_ns,
        })?
        else {
            return Err(Error::PlayerUnavailable);
        };
        Ok(Outcome::ImportStatus {
            state: if indexed {
                State::Indexed
            } else {
                State::Pending
            },
        })
    }

    fn rescan(&mut self) -> Result<Outcome, Error> {
        if self
            .last_scan
            .is_some_and(|at| at.elapsed() < RESCAN_INTERVAL)
        {
            return Err(Error::Busy);
        }
        let Answer::RescanQueued = self.ask(Ask::Rescan)? else {
            return Err(Error::PlayerUnavailable);
        };
        self.last_scan = Some(Instant::now());
        Ok(Outcome::RescanQueued)
    }
}

fn send_response(socket: &mut UnixStream, response: &Response) -> io::Result<()> {
    socket.set_write_timeout(Some(HEADER_TIME))?;
    let mut data = serde_json::to_vec(response).map_err(io::Error::other)?;
    data.push(b'\n');
    socket.write_all(&data)
}

struct TimedInput<'a> {
    socket: &'a UnixStream,
    closing: &'a AtomicBool,
    until: Instant,
}

impl Read for TimedInput<'_> {
    fn read(&mut self, data: &mut [u8]) -> io::Result<usize> {
        let left = self.until.saturating_duration_since(Instant::now());
        if left.is_zero() || self.closing.load(Ordering::Acquire) {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "media SDK request deadline",
            ));
        }
        self.socket.set_read_timeout(Some(left))?;
        self.socket.read(data)
    }
}
