//! Typed requests and job polling for the Y2Tube HTTPS API.
use crate::shelf::{read_bounded, Shelf};
use crate::types::{valid_id, QUALITIES};
use crate::{Media, Settings, Video};
use serde::{de::DeserializeOwned, Deserialize};
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

const JSON_LIMIT: u64 = 128 * 1024;
const THUMB_LIMIT: u64 = 256 * 1024;
pub const CANCELLED: &str = "Download cancelled";
static TEMP: AtomicU64 = AtomicU64::new(0);

#[derive(Deserialize)]
struct SearchResponse {
    items: Vec<Video>,
}

#[derive(Deserialize)]
struct Failure {
    error: String,
}

#[derive(Deserialize)]
struct Job {
    job: String,
    video: String,
    state: String,
    bytes: u64,
    total: Option<u64>,
    height: Option<u32>,
    error: Option<String>,
}

fn error_label(code: &str) -> &'static str {
    match code {
        "unauthorized" => "API token was rejected",
        "queue_full" => "Server download queue is full. Try again shortly.",
        "rate_limited" => "Server request limit reached. Try again shortly.",
        "cache_full" => "Server storage is full. Try again later.",
        "job_expired" | "job_not_found" => "Server copy expired. Download again.",
        "video_not_in_catalog" => "Video is outside this server’s authorized catalog",
        "compatible_format_unavailable" => "No compatible H.264/AAC format at this quality",
        "source_restricted_or_unavailable" => "Source is restricted or unavailable",
        "video_too_large" => "Video exceeds the file size limit",
        _ => "Server could not complete the request",
    }
}

fn encoded(value: &str) -> String {
    let mut output = String::new();
    for b in value.bytes() {
        if b.is_ascii_alphanumeric() || b == b'-' || b == b'_' {
            output.push(char::from(b));
        } else {
            output.push_str(&format!("%{b:02X}"));
        }
    }
    output
}

struct Target<'a> {
    path: &'a Path,
    max: u64,
    seconds: u32,
}

pub struct Request<'a> {
    pub config: &'a str,
    pub method: &'a str,
    pub body: Option<&'a str>,
    pub path: &'a Path,
    pub maximum: u64,
    pub seconds: u32,
    pub cancelled: &'a AtomicBool,
}

pub type SendRequest = fn(Request<'_>, &mut dyn FnMut(u64)) -> Result<bool, String>;

pub struct Client {
    settings: Settings,
    shelf: Shelf,
    send: SendRequest,
}

impl Client {
    pub fn new(settings: Settings, shelf: Shelf, send: SendRequest) -> Result<Self, String> {
        if !Settings::valid_url(&settings.api_url) || !settings.paired() {
            return Err("Configure the API server and install a pairing file".into());
        }
        Ok(Self {
            settings,
            shelf,
            send,
        })
    }

    fn request(
        &self,
        endpoint: &str,
        method: &str,
        body: Option<&str>,
        target: Target<'_>,
        cancelled: &AtomicBool,
        mut progress: impl FnMut(u64),
    ) -> Result<bool, String> {
        if cancelled.load(Ordering::Relaxed) {
            return Err(CANCELLED.into());
        }
        let config = format!(
            "url = \"{}{endpoint}\"\nheader = \"Authorization: Bearer {}\"\n",
            self.settings.api_url, self.settings.token
        );
        (self.send)(
            Request {
                config: &config,
                method,
                body,
                path: target.path,
                maximum: target.max,
                seconds: target.seconds,
                cancelled,
            },
            &mut progress,
        )
    }

    fn temporary(&self) -> std::path::PathBuf {
        self.shelf.root.join(format!(
            "reply-{}-{}.tmp",
            std::process::id(),
            TEMP.fetch_add(1, Ordering::Relaxed)
        ))
    }

    fn json<T: DeserializeOwned>(
        &self,
        endpoint: &str,
        method: &str,
        body: Option<&str>,
        cancelled: &AtomicBool,
    ) -> Result<T, String> {
        let temp = self.temporary();
        let reply = self
            .request(
                endpoint,
                method,
                body,
                Target {
                    path: &temp,
                    max: JSON_LIMIT,
                    seconds: 10,
                },
                cancelled,
                |_| {},
            )
            .and_then(|ok| {
                let bytes = read_bounded(&temp, JSON_LIMIT)
                    .map_err(|_| "Could not read server response")?;
                if !ok {
                    return Err(serde_json::from_slice::<Failure>(&bytes)
                        .map_or("Server request failed", |failure| {
                            error_label(&failure.error)
                        })
                        .into());
                }
                serde_json::from_slice(&bytes).map_err(|_| "Invalid server response".into())
            });
        let _ = fs::remove_file(temp);
        reply
    }

    pub fn search(&self, query: &str) -> Result<Vec<Video>, String> {
        let reply: SearchResponse = self.json(
            &format!("/search?q={}", encoded(query)),
            "GET",
            None,
            &AtomicBool::new(false),
        )?;
        Ok(reply
            .items
            .into_iter()
            .filter(Video::valid)
            .take(24)
            .collect())
    }

    pub fn info(&self, id: &str) -> Result<Video, String> {
        if !valid_id(id) {
            return Err("Invalid video ID".into());
        }
        let video: Video = self.json(
            &format!("/info?id={id}"),
            "GET",
            None,
            &AtomicBool::new(false),
        )?;
        if !video.valid() || video.id != id {
            return Err("Invalid video information".into());
        }
        Ok(video)
    }

    pub fn with_thumbnail<T>(
        &self,
        id: &str,
        decode: impl FnOnce(&Path) -> Result<T, String>,
    ) -> Result<T, String> {
        if !valid_id(id) {
            return Err("Invalid video ID".into());
        }
        let temp = self.temporary();
        let target = Target {
            path: &temp,
            max: THUMB_LIMIT,
            seconds: 8,
        };
        let result = self
            .request(
                &format!("/thumbnail?id={id}"),
                "GET",
                None,
                target,
                &AtomicBool::new(false),
                |_| {},
            )
            .and_then(|ok| {
                if !ok {
                    return Err("Thumbnail unavailable".into());
                }
                let bytes =
                    read_bounded(&temp, THUMB_LIMIT).map_err(|_| "Thumbnail unavailable")?;
                if !bytes.starts_with(&[0xff, 0xd8, 0xff]) {
                    return Err("Invalid JPEG thumbnail".into());
                }
                decode(&temp)
            });
        let _ = fs::remove_file(temp);
        result
    }

    pub fn download(
        &self,
        video: Video,
        quality: u32,
        cancelled: &AtomicBool,
        mut report: impl FnMut(String),
    ) -> Result<Media, String> {
        if !video.valid() || !video.qualities.contains(&quality) {
            return Err("Invalid video or quality".into());
        }
        if self
            .shelf
            .room()
            .map_err(|_| "Could not check device storage")?
            < 12
        {
            return Err("Y2Tube storage is full".into());
        }
        let body = serde_json::json!({ "id": video.id, "quality": quality }).to_string();
        let job: Job = self.json("/download", "POST", Some(&body), &AtomicBool::new(false))?;
        if !job_id(&job.job) || job.video != video.id {
            return Err("Invalid job response".into());
        }
        let key = job.job.clone();
        let result = self
            .ready(job, &video.id, cancelled, &mut report)
            .and_then(|job| self.transfer(video, job, cancelled, report));
        let _: Result<Job, _> = self.json(
            &format!("/file?job={key}"),
            "DELETE",
            None,
            &AtomicBool::new(false),
        );
        result
    }

    fn ready(
        &self,
        mut job: Job,
        video: &str,
        cancelled: &AtomicBool,
        report: &mut impl FnMut(String),
    ) -> Result<Job, String> {
        let until = Instant::now() + Duration::from_secs(12 * 60);
        let expected = job.job.clone();
        while Instant::now() < until {
            if cancelled.load(Ordering::Relaxed) {
                return Err(CANCELLED.into());
            }
            if job.job != expected || job.video != video {
                return Err("Invalid job response".into());
            }
            match job.state.as_str() {
                "ready" => return Ok(job),
                "queued" => report("Waiting for server".into()),
                "running" => report(progress_text("Preparing", job.bytes, job.total)),
                "failed" => return Err(error_label(job.error.as_deref().unwrap_or("")).into()),
                "cancelling" | "cancelled" => return Err(CANCELLED.into()),
                _ => return Err("Invalid job state".into()),
            }
            for _ in 0..10 {
                if cancelled.load(Ordering::Relaxed) {
                    return Err(CANCELLED.into());
                }
                std::thread::sleep(Duration::from_millis(200));
            }
            job = self.json(&format!("/status?job={expected}"), "GET", None, cancelled)?;
        }
        Err("Server preparation timed out".into())
    }

    fn transfer(
        &self,
        video: Video,
        job: Job,
        cancelled: &AtomicBool,
        mut report: impl FnMut(String),
    ) -> Result<Media, String> {
        let room = self
            .shelf
            .room()
            .map_err(|_| "Could not check device storage")?;
        if job.bytes < 12 || job.bytes > room {
            return Err("Video does not fit on the Y2Tube shelf".into());
        }
        let height = job
            .height
            .filter(|h| QUALITIES.contains(h))
            .ok_or("Unsupported MP4 size")?;
        let path = self
            .shelf
            .path(&video.id, "part")
            .map_err(|_| "Invalid video ID")?;
        let target = Target {
            path: &path,
            max: job.bytes,
            seconds: 300,
        };
        let item = Media {
            video,
            height,
            bytes: job.bytes,
        };
        let result = self
            .request(
                &format!("/file?job={}", job.job),
                "GET",
                None,
                target,
                cancelled,
                |b| report(progress_text("Saving", b, Some(job.bytes))),
            )
            .and_then(|ok| {
                if !ok || cancelled.load(Ordering::Relaxed) {
                    return Err(if ok {
                        CANCELLED
                    } else {
                        "Server transfer failed"
                    }
                    .into());
                }
                self.shelf
                    .commit(&item)
                    .map_err(|_| "Could not save the complete MP4".into())
            });
        let _ = fs::remove_file(path);
        result.map(|()| item)
    }
}

fn job_id(value: &str) -> bool {
    value.len() == 32
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn progress_text(label: &str, current: u64, total: Option<u64>) -> String {
    match total.filter(|n| *n > 0) {
        Some(total) => format!(
            "{label} · {}%",
            current.saturating_mul(100).min(total.saturating_mul(100)) / total
        ),
        None if current > 0 => format!("{label} · {} KB", current / 1024),
        None => label.into(),
    }
}
