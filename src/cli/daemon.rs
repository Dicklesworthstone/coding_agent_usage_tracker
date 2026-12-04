//! Local lifecycle control for the background usage monitor.

use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, ErrorKind, Read, Seek, SeekFrom};
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use chrono::{DateTime, Utc};
use fs2::FileExt;
use serde::{Deserialize, Serialize};

use crate::cli::args::{DaemonCommand, OutputFormat, ServeArgs};
use crate::error::{CautError, Result};
use crate::storage::{AppPaths, cache};

const TIMEOUT: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(100);

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct ServerInfo {
    pid: u32,
    bind: IpAddr,
    port: u16,
    started_at: DateTime<Utc>,
}

impl ServerInfo {
    fn stop_path(&self, path: &Path) -> PathBuf {
        sidecar(
            path,
            &format!(".stop.{}.{}", self.pid, self.started_at.timestamp_micros()),
        )
    }
}

pub(super) fn discovery_path(path: Option<&Path>) -> PathBuf {
    path.map_or_else(
        || AppPaths::new().data.join("caut-server.json"),
        PathBuf::from,
    )
}

fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

fn private_options() -> OpenOptions {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut options = OpenOptions::new();
        options.mode(0o600);
        options
    }
    #[cfg(not(unix))]
    {
        OpenOptions::new()
    }
}

/// The OS releases this lock even after a crash. Keep the lock file across
/// runs so contenders always lock the same inode.
pub(crate) struct Registration {
    _lock: File,
    discovery: PathBuf,
    stop_path: PathBuf,
}

impl Registration {
    pub(crate) fn publish(path: Option<&Path>, addr: SocketAddr) -> Result<Self> {
        let discovery = discovery_path(path);
        if let Some(parent) = discovery.parent() {
            fs::create_dir_all(parent)?;
        }
        let lock = private_options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(sidecar(&discovery, ".lock"))?;
        FileExt::try_lock_exclusive(&lock).map_err(|error| {
            if contended(&error) {
                CautError::Config(format!("Another monitor owns {}", discovery.display()))
            } else {
                error.into()
            }
        })?;
        let info = ServerInfo {
            pid: std::process::id(),
            bind: addr.ip(),
            port: addr.port(),
            started_at: Utc::now(),
        };
        let stop_path = info.stop_path(&discovery);
        cache::write(&discovery, &info)?;
        Ok(Self {
            _lock: lock,
            discovery,
            stop_path,
        })
    }

    pub(super) async fn shutdown_requested(&self) {
        loop {
            if self.stop_path.is_file() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(400)).await;
        }
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.stop_path);
        let _ = fs::remove_file(&self.discovery);
    }
}

fn contended(error: &std::io::Error) -> bool {
    error.raw_os_error() == fs2::lock_contended_error().raw_os_error()
}

fn read_info(path: &Path) -> Result<Option<ServerInfo>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// A discovery record can survive a crash. Only a live lock owner counts.
fn running(path: &Path) -> Result<Option<ServerInfo>> {
    if !path.try_exists()? {
        return Ok(None);
    }
    let file = match File::open(sidecar(path, ".lock")) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    match FileExt::try_lock_shared(&file) {
        Ok(()) => Ok(None),
        Err(error) if contended(&error) => read_info(path),
        Err(error) => Err(error.into()),
    }
}

/// A wildcard listener can be reached on the matching loopback interface.
pub(super) fn discover_address(path: Option<&Path>) -> Result<Option<SocketAddr>> {
    Ok(running(&discovery_path(path))?.map(|info| {
        let ip = match info.bind {
            IpAddr::V4(ip) if ip.is_unspecified() => IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            IpAddr::V6(ip) if ip.is_unspecified() => IpAddr::V6(std::net::Ipv6Addr::LOCALHOST),
            ip => ip,
        };
        SocketAddr::new(ip, info.port)
    }))
}

async fn start(args: &ServeArgs, path: &Path) -> Result<ServerInfo> {
    if args.foreground {
        return Err(CautError::Config(
            "Use caut serve to run the monitor in the foreground".into(),
        ));
    }
    if running(path)?.is_some() {
        return Err(CautError::Config(format!(
            "A monitor is already running at {}",
            path.display()
        )));
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let log_path = sidecar(path, ".log");
    let log = private_options()
        .create(true)
        .append(true)
        .open(&log_path)?;
    let mut command = Command::new(std::env::current_exe()?);
    command
        .arg("serve")
        .arg("--pid-file")
        .arg(path)
        .arg("--bind")
        .arg(&args.bind)
        .arg("--port")
        .arg(args.port.to_string())
        .arg("--interval")
        .arg(args.interval.to_string())
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    if let Some(provider) = &args.provider {
        command.arg("--provider").arg(provider);
    }
    if args.all_accounts {
        command.arg("--all-accounts");
    }
    if let Some(source) = &args.source {
        command.arg("--source").arg(source);
    }
    if let Some(path) = &args.api_token_file {
        command.arg("--api-token-file").arg(path);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let previous = read_info(path).ok().flatten();
    let mut child = tokio::process::Command::from(command).spawn()?;
    let deadline = tokio::time::Instant::now() + TIMEOUT;
    loop {
        if let Some(status) = child.try_wait()? {
            return Err(CautError::Config(format!(
                "Monitor exited with {status}. See {}",
                log_path.display()
            )));
        }
        if let Ok(Some(info)) = read_info(path)
            && Some(info.pid) == child.id()
            && previous.as_ref() != Some(&info)
        {
            return Ok(info);
        }
        if tokio::time::Instant::now() >= deadline {
            child.kill().await?;
            return Err(CautError::Config(format!(
                "Monitor startup timed out. See {}",
                log_path.display()
            )));
        }
        tokio::time::sleep(POLL).await;
    }
}

async fn stop(path: &Path) -> Result<()> {
    let Some(info) = running(path)? else {
        return Ok(());
    };
    let stop_path = info.stop_path(path);
    private_options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&stop_path)?;
    let deadline = tokio::time::Instant::now() + TIMEOUT;
    while running(path)?.as_ref() == Some(&info) {
        if tokio::time::Instant::now() >= deadline {
            return Err(CautError::Config(
                "Monitor did not stop within ten seconds".into(),
            ));
        }
        tokio::time::sleep(POLL).await;
    }
    // The owner may have exited between reading discovery and signaling it.
    let _ = fs::remove_file(stop_path);
    Ok(())
}

fn recent_logs(path: &Path, lines: usize) -> Result<Vec<String>> {
    if lines == 0 {
        return Ok(Vec::new());
    }
    let mut file = File::open(sidecar(path, ".log"))?;
    let end = file.metadata()?.len();
    let mut offset = end;
    let mut remaining = lines;
    let mut buffer = [0_u8; 8192];
    'blocks: while offset > 0 {
        let size = usize::try_from(offset.min(8192)).expect("block size fits usize");
        offset -= size as u64;
        file.seek(SeekFrom::Start(offset))?;
        file.read_exact(&mut buffer[..size])?;
        for i in (0..size).rev() {
            if buffer[i] == b'\n' && offset + i as u64 + 1 < end {
                remaining -= 1;
                if remaining == 0 {
                    offset += i as u64 + 1;
                    break 'blocks;
                }
            }
        }
    }
    file.seek(SeekFrom::Start(offset))?;
    Ok(BufReader::new(file.take(end - offset))
        .lines()
        .collect::<std::io::Result<_>>()?)
}

/// Execute a local monitor lifecycle command.
///
/// # Errors
/// Returns an error if startup, shutdown, discovery or log access fails.
pub async fn execute(cmd: &DaemonCommand, format: OutputFormat, pretty: bool) -> Result<()> {
    let info = match cmd {
        DaemonCommand::Start(args) => {
            Some(start(args, &discovery_path(args.pid_file.as_deref())).await?)
        }
        DaemonCommand::Status { pid_file } => running(&discovery_path(pid_file.as_deref()))?,
        DaemonCommand::Stop { pid_file } => {
            stop(&discovery_path(pid_file.as_deref())).await?;
            None
        }
        DaemonCommand::Logs { pid_file, lines } => {
            let recent = recent_logs(&discovery_path(pid_file.as_deref()), *lines)?;
            if format == OutputFormat::Json {
                print_json(&recent, pretty)?;
            } else {
                for line in recent {
                    println!("{line}");
                }
            }
            return Ok(());
        }
    };
    let status = if info.is_some() { "running" } else { "stopped" };
    if format == OutputFormat::Json {
        print_json(
            &serde_json::json!({"status": status, "server": info}),
            pretty,
        )?;
    } else if let Some(info) = info {
        println!(
            "Monitor {status} (PID {}, http://{})",
            info.pid,
            SocketAddr::new(info.bind, info.port)
        );
    } else {
        println!("Monitor {status}");
    }
    Ok(())
}

fn print_json(value: &impl Serialize, pretty: bool) -> Result<()> {
    let text = if pretty {
        serde_json::to_string_pretty(value)?
    } else {
        serde_json::to_string(value)?
    };
    println!("{text}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn stop_targets_live_owner_and_ignores_stale_discovery() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("monitor.json");
        let addr = "127.0.0.1:49152".parse().unwrap();
        let first = Registration::publish(Some(&path), addr).unwrap();
        let mut info = running(&path).unwrap().unwrap();
        assert_eq!(info.port, 49152);
        assert!(Registration::publish(Some(&path), addr).is_err());
        drop(first);
        // Simulate a discovery file left behind by an unclean exit.
        info.started_at -= chrono::Duration::hours(1);
        cache::write(&path, &info).unwrap();
        assert!(running(&path).unwrap().is_none());
        stop(&path).await.unwrap();
        assert!(!info.stop_path(&path).exists());

        let current = Registration::publish(Some(&path), addr).unwrap();
        assert_ne!(current.stop_path, info.stop_path(&path));
        fs::write(info.stop_path(&path), b"").unwrap();
        assert!(!current.stop_path.exists());
        let ((), stopped) = tokio::join!(
            async {
                current.shutdown_requested().await;
                drop(current);
            },
            stop(&path),
        );
        stopped.unwrap();
        assert!(running(&path).unwrap().is_none());
    }

    #[test]
    fn tail_reads_across_blocks_and_preserves_last_unterminated_line() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("monitor.json");
        let log = sidecar(&path, ".log");
        let extended_line = "x".repeat(9000);
        fs::write(&log, format!("first\n{extended_line}\nlast")).unwrap();
        assert_eq!(
            recent_logs(&path, 2).unwrap(),
            [extended_line, "last".to_string()]
        );
        fs::write(&log, b"first\n\nlast\n").unwrap();
        assert_eq!(recent_logs(&path, 2).unwrap(), ["", "last"]);
        assert_eq!(recent_logs(&path, 0).unwrap(), [] as [String; 0]);
    }
}
