//! Y2Tube's bounded HTTPS request through the device's curl executable.
use reborn_core::y2tube::api::{Request, CANCELLED};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

pub fn send(request: Request<'_>, progress: &mut dyn FnMut(u64)) -> Result<bool, String> {
    let data = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(request.path)
        .map_err(|_| "Cannot create a private download file")?;
    let mut command = Command::new("/usr/bin/curl");
    command
        .args(["--disable", "--config", "-", "--silent", "--globoff"])
        .args(["--proto", "=https", "--noproxy", "*", "--fail-with-body"])
        .args([
            "--connect-timeout",
            "5",
            "--max-time",
            &request.seconds.to_string(),
        ])
        .args([
            "--max-filesize",
            &request.maximum.to_string(),
            "--request",
            request.method,
        ]);
    if let Some(body) = request.body {
        command.args([
            "--header",
            "Content-Type: application/json",
            "--data-binary",
            body,
        ]);
    }
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(data)
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| "HTTPS client is unavailable")?;
    if !child
        .stdin
        .take()
        .is_some_and(|mut input| input.write_all(request.config.as_bytes()).is_ok())
    {
        stop(&mut child);
        return Err("Could not start the HTTPS request".into());
    }
    wait(child, request, progress)
}

fn stop(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

fn wait(
    mut child: Child,
    request: Request<'_>,
    progress: &mut dyn FnMut(u64),
) -> Result<bool, String> {
    let deadline = Instant::now() + Duration::from_secs(u64::from(request.seconds) + 1);
    let mut written = 0;
    loop {
        let size = fs::metadata(request.path).map_or(0, |stat| stat.len());
        if request.cancelled.load(Ordering::Relaxed)
            || size > request.maximum
            || Instant::now() > deadline
        {
            stop(&mut child);
            return Err(if request.cancelled.load(Ordering::Relaxed) {
                CANCELLED
            } else if size > request.maximum {
                "Response exceeds the size limit"
            } else {
                "Network request timed out"
            }
            .into());
        }
        if size != written {
            progress(size);
            written = size;
        }
        match child.try_wait() {
            Ok(Some(exit)) if exit.success() => return Ok(true),
            Ok(Some(exit)) if exit.code() == Some(22) => return Ok(false),
            Ok(Some(_)) => {
                return Err("Network request failed. Check Wi-Fi and the API URL.".into())
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(200)),
            Err(_) => {
                stop(&mut child);
                return Err("HTTPS client could not finish".into());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use reborn_core::y2tube::{api::Client, shelf::Shelf, Settings};

    #[test]
    fn unreachable_server_reports_failure_and_removes_response_file() {
        let root = std::env::temp_dir().join(format!("y2tube-net-{}", std::process::id()));
        let shelf = Shelf::open(root.clone()).unwrap();
        let settings = Settings {
            api_url: "https://127.0.0.1:1/y2tube".into(),
            token: "X".repeat(43),
            ..Settings::default()
        };
        let client = Client::new(settings, shelf.clone(), send).unwrap();
        assert_eq!(
            client.search("offline").unwrap_err(),
            "Network request failed. Check Wi-Fi and the API URL."
        );
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
        assert!(shelf.list().unwrap().is_empty());
        fs::remove_dir_all(root).unwrap();
    }
}
