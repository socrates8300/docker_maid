//! Process output: stdout and stderr, or one size-bounded daemon log.

use crate::OutputFormat;
use docker_maid::machine;
use fs2::FileExt;
use std::borrow::Cow;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock, PoisonError};

/// Most bytes the daemon log may hold. One rotated file is kept, so the pair
/// stays within twice this size.
const MAX_LOG_BYTES: u64 = 5 * 1024 * 1024;

static DAEMON_LOG: OnceLock<Mutex<RotatingLog>> = OnceLock::new();

/// Send all later output to `path` instead of stdout and stderr.
pub(crate) fn redirect_to_log(path: &Path) -> io::Result<()> {
    let log = RotatingLog::open(path.to_path_buf(), MAX_LOG_BYTES)?;
    DAEMON_LOG
        .set(Mutex::new(log))
        .map_err(|_| io::Error::other("the daemon log is already open"))
}

/// Append-only log that this process alone writes.
struct RotatingLog {
    path: PathBuf,
    file: File,
    max_bytes: u64,
    /// Held for the life of the log, so no second writer can rotate it.
    _lock: File,
}

impl RotatingLog {
    fn open(path: PathBuf, max_bytes: u64) -> io::Result<Self> {
        let lock = open_private(&with_suffix(&path, ".lock"))?;
        FileExt::try_lock_exclusive(&lock).map_err(|error| {
            if error.kind() == fs2::lock_contended_error().kind() {
                io::Error::other("another daemon is already writing this log")
            } else {
                error
            }
        })?;
        let rotated = rotated_path(&path);
        if fs::symlink_metadata(&rotated).is_ok() {
            keep_newest(&open_private(&rotated)?, max_bytes)?;
        }
        let file = open_private(&path)?;
        keep_newest(&file, max_bytes)?;
        Ok(Self {
            path,
            file,
            max_bytes,
            _lock: lock,
        })
    }

    fn write(&mut self, payload: &[u8]) -> io::Result<()> {
        let payload = bounded(payload, self.max_bytes);
        let bytes = self.file.metadata()?.len();
        if bytes > 0 && bytes.saturating_add(byte_count(&payload)) > self.max_bytes {
            fs::rename(&self.path, rotated_path(&self.path))?;
            self.file = open_private(&self.path)?;
        }
        self.file.write_all(&payload)
    }
}

fn byte_count(payload: &[u8]) -> u64 {
    u64::try_from(payload.len()).unwrap_or(u64::MAX)
}

/// Replace a record that alone exceeds the cap.
///
/// A JSON document becomes a warning document, because a shortened one would
/// not parse. Text keeps its beginning.
fn bounded(payload: &[u8], max_bytes: u64) -> Cow<'_, [u8]> {
    if byte_count(payload) <= max_bytes {
        return Cow::Borrowed(payload);
    }
    let size = payload.len();
    let limit = usize::try_from(max_bytes).unwrap_or(usize::MAX);
    let is_json = payload.starts_with(b"{");
    let notice = if is_json {
        machine::to_line(&machine::warning_document(
            "log_record_too_large",
            &format!("dropped a {size}-byte record that exceeds the {max_bytes}-byte log limit"),
        ))
        .unwrap_or_default()
    } else {
        format!("\n[shortened from {size} bytes to fit the log limit]\n").into_bytes()
    };
    let head = if is_json {
        &[]
    } else {
        let mut end = limit.saturating_sub(notice.len());
        // Do not split a UTF-8 character.
        while end > 0 && payload[end] & 0b1100_0000 == 0b1000_0000 {
            end -= 1;
        }
        &payload[..end]
    };
    let mut record = [head, &notice].concat();
    record.truncate(limit);
    Cow::Owned(record)
}

/// Shrink an existing log to its newest whole lines within `max_bytes`.
fn keep_newest(mut file: &File, max_bytes: u64) -> io::Result<()> {
    let bytes = file.metadata()?.len();
    if bytes <= max_bytes {
        return Ok(());
    }
    // Start one byte early, so a line that begins exactly at the cut survives.
    file.seek(SeekFrom::Start(bytes - max_bytes - 1))?;
    let mut tail = Vec::new();
    file.take(max_bytes + 1).read_to_end(&mut tail)?;
    let start = tail
        .iter()
        .position(|byte| *byte == b'\n')
        .map_or(tail.len(), |newline| newline + 1);
    file.set_len(0)?;
    file.write_all(&tail[start..])
}

/// Open a log file that only its owner can read, creating it if needed.
///
/// Records can carry Docker labels, so a symbolic link, a hard link, or
/// anything but a regular file is refused, and loose permissions on an existing
/// file are tightened before any write. Checks run on the open handle, so the
/// path cannot be swapped between check and use.
fn open_private(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.create(true).read(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // Without O_NONBLOCK, opening a FIFO could wait forever.
        options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path).map_err(|error| {
        if fs::symlink_metadata(path).is_ok_and(|found| found.file_type().is_symlink()) {
            unsafe_destination(path, "is a symbolic link")
        } else {
            error
        }
    })?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(unsafe_destination(path, "is not a regular file"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        if metadata.nlink() > 1 {
            return Err(unsafe_destination(path, "has another hard link"));
        }
        // Fails unless this user owns the file.
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    Ok(file)
}

fn unsafe_destination(path: &Path, problem: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("{} {problem}", path.display()),
    )
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

fn rotated_path(path: &Path) -> PathBuf {
    with_suffix(path, ".1")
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

    fn length(path: &Path) -> u64 {
        fs::metadata(path).expect("log metadata").len()
    }

    #[test]
    fn a_record_larger_than_the_cap_is_replaced_by_a_bounded_one() {
        let path = log_path("large");
        let mut log = RotatingLog::open(path.clone(), 300).expect("open log");
        let json = format!("{{\"plan\":\"{}\"}}\n", "x".repeat(1_000));
        log.write(json.as_bytes()).expect("write large JSON");
        let line = fs::read_to_string(&path).expect("read log");
        let notice: serde_json::Value = serde_json::from_str(&line).expect("one JSON line");
        assert_eq!(notice["warning"]["kind"], "log_record_too_large");

        log.write("é".repeat(1_000).as_bytes())
            .expect("write large text");
        let text = fs::read_to_string(&path).expect("shortened text is UTF-8");
        assert!(text.starts_with('é') && text.contains("shortened from 2000 bytes"));
        assert!(length(&path) <= 300);
        assert!(length(&rotated_path(&path)) <= 300);
        fs::remove_dir_all(path.parent().expect("log directory")).expect("remove log directory");
    }

    #[test]
    fn oversized_existing_logs_keep_only_their_newest_lines() {
        let path = log_path("oversized");
        for existing in [path.clone(), rotated_path(&path)] {
            fs::write(existing, "0123456\n".repeat(100)).expect("seed log");
        }
        drop(RotatingLog::open(path.clone(), 100).expect("open log"));

        for existing in [path.clone(), rotated_path(&path)] {
            let kept = fs::read_to_string(existing).expect("read log");
            assert_eq!(kept, "0123456\n".repeat(12));
        }
        fs::remove_dir_all(path.parent().expect("log directory")).expect("remove log directory");
    }

    #[test]
    fn a_second_writer_is_refused_until_the_first_closes() {
        let path = log_path("writers");
        let first = RotatingLog::open(path.clone(), 100).expect("open log");
        let error = RotatingLog::open(path.clone(), 100)
            .err()
            .expect("second writer is refused");
        assert!(error.to_string().contains("another daemon"), "{error}");
        drop(first);
        drop(RotatingLog::open(path.clone(), 100).expect("reopen log"));
        fs::remove_dir_all(path.parent().expect("log directory")).expect("remove log directory");
    }

    #[cfg(unix)]
    #[test]
    fn unsafe_destinations_are_refused_and_loose_permissions_tightened() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let path = log_path("private");
        let target = path.with_file_name("target");
        fs::write(&target, "untouched").expect("write target");

        for link in [
            path.clone(),
            rotated_path(&path),
            with_suffix(&path, ".lock"),
        ] {
            let _ = fs::remove_file(&link);
            symlink(&target, &link).expect("create symbolic link");
            assert!(RotatingLog::open(path.clone(), 100).is_err(), "{link:?}");
            fs::remove_file(&link).expect("remove symbolic link");
        }
        fs::hard_link(&target, &path).expect("create hard link");
        assert!(RotatingLog::open(path.clone(), 100).is_err());
        fs::remove_file(&path).expect("remove hard link");
        assert_eq!(
            fs::read_to_string(&target).expect("read target"),
            "untouched"
        );

        fs::write(&path, "old\n").expect("write loose log");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).expect("loosen log");
        drop(RotatingLog::open(path.clone(), 100).expect("open loose log"));
        let mode = fs::metadata(&path)
            .expect("log metadata")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        fs::remove_dir_all(path.parent().expect("log directory")).expect("remove log directory");
    }
}
