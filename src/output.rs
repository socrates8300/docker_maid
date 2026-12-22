//! Process output: stdout and stderr, or one size-bounded daemon log.

use crate::OutputFormat;
use docker_maid::machine;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock, PoisonError};

/// Size at which the daemon log rotates. One rotated file is kept, so the pair
/// stays under twice this size.
const MAX_LOG_BYTES: u64 = 5 * 1024 * 1024;

static DAEMON_LOG: OnceLock<Mutex<RotatingLog>> = OnceLock::new();

/// Send all later output to `path` instead of stdout and stderr.
pub(crate) fn redirect_to_log(path: &Path) -> io::Result<()> {
    let log = RotatingLog::open(path.to_path_buf(), MAX_LOG_BYTES)?;
    DAEMON_LOG
        .set(Mutex::new(log))
        .map_err(|_| io::Error::other("the daemon log is already open"))
}

struct RotatingLog {
    path: PathBuf,
    file: File,
    bytes: u64,
    max_bytes: u64,
}

impl RotatingLog {
    fn open(path: PathBuf, max_bytes: u64) -> io::Result<Self> {
        let file = open_append(&path)?;
        let bytes = file.metadata()?.len();
        Ok(Self {
            path,
            file,
            bytes,
            max_bytes,
        })
    }

    fn write(&mut self, payload: &[u8]) -> io::Result<()> {
        let length = u64::try_from(payload.len()).unwrap_or(u64::MAX);
        if self.bytes > 0 && self.bytes.saturating_add(length) > self.max_bytes {
            fs::rename(&self.path, rotated_path(&self.path))?;
            self.file = open_append(&self.path)?;
            self.bytes = 0;
        }
        self.file.write_all(payload)?;
        self.bytes = self.bytes.saturating_add(length);
        Ok(())
    }
}

fn open_append(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

fn rotated_path(path: &Path) -> PathBuf {
    let mut rotated = path.as_os_str().to_owned();
    rotated.push(".1");
    PathBuf::from(rotated)
}

fn write_log(payload: &[u8]) -> Option<io::Result<()>> {
    DAEMON_LOG.get().map(|log| {
        log.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .write(payload)
    })
}

pub(crate) fn write_payload(payload: &[u8]) -> io::Result<()> {
    if let Some(result) = write_log(payload) {
        return result;
    }
    let stdout = io::stdout();
    let mut writer = stdout.lock();
    writer.write_all(payload)?;
    writer.flush()
}

pub(crate) fn write_json_payload(value: &serde_json::Value) -> io::Result<()> {
    let payload = machine::to_line(value).map_err(io::Error::other)?;
    write_payload(&payload)
}

pub(crate) fn write_serializable_payload(value: &impl serde::Serialize) -> io::Result<()> {
    let value = serde_json::to_value(value).map_err(io::Error::other)?;
    write_json_payload(&value)
}

pub(crate) fn write_diagnostic(message: &str) {
    write_diagnostic_bytes(format!("{message}\n").as_bytes());
}

pub(crate) fn write_error_diagnostic(format: OutputFormat, kind: &str, message: &str) {
    if format == OutputFormat::Json {
        write_json_diagnostic(&machine::error_document(kind, message.trim_end()));
    } else {
        write_diagnostic(&format!("error: {}", message.trim_end()));
    }
}

pub(crate) fn write_warning_diagnostic(format: OutputFormat, kind: &str, message: &str) {
    if format == OutputFormat::Json {
        write_json_diagnostic(&machine::warning_document(kind, message));
    } else {
        write_diagnostic(&format!("warning: {message}"));
    }
}

fn write_json_diagnostic(value: &serde_json::Value) {
    if let Ok(payload) = machine::to_line(value) {
        write_diagnostic_bytes(&payload);
    }
}

fn write_diagnostic_bytes(payload: &[u8]) {
    // A diagnostic the log cannot take still reaches stderr.
    if matches!(write_log(payload), Some(Ok(()))) {
        return;
    }
    let stderr = io::stderr();
    let mut writer = stderr.lock();
    let _ = writer.write_all(payload);
    let _ = writer.flush();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn log_path(label: &str) -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("docker-maid-log-{label}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("create log directory");
        root.join("daemon.log")
    }

    #[test]
    fn the_log_and_its_rotated_file_stay_within_the_cap() {
        let path = log_path("cap");
        let mut log = RotatingLog::open(path.clone(), 100).expect("open log");
        for index in 0..500 {
            log.write(format!("line {index:04}\n").as_bytes())
                .expect("write log line");
        }

        let active = fs::read_to_string(&path).expect("read active log");
        let rotated = fs::read_to_string(rotated_path(&path)).expect("read rotated log");
        assert!(active.len() <= 100, "active log is {} bytes", active.len());
        assert!(
            rotated.len() <= 100,
            "rotated log is {} bytes",
            rotated.len()
        );
        assert!(active.ends_with("line 0499\n"), "{active}");
        fs::remove_dir_all(path.parent().expect("log directory")).expect("remove log directory");
    }

    #[test]
    fn reopening_an_existing_log_counts_its_size() {
        let path = log_path("reopen");
        fs::write(&path, [b'x'; 95]).expect("seed log");
        let mut log = RotatingLog::open(path.clone(), 100).expect("open log");
        log.write(b"after restart\n").expect("write log line");

        assert_eq!(
            fs::read_to_string(&path).expect("read active log"),
            "after restart\n"
        );
        assert_eq!(
            fs::metadata(rotated_path(&path))
                .expect("rotated log exists")
                .len(),
            95
        );
        fs::remove_dir_all(path.parent().expect("log directory")).expect("remove log directory");
    }
}
