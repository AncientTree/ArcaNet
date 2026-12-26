//! Tracing filter and size-based rotating zstd-compressed file logger.

use arcanet_config::Config;
use std::{
    fs::{self, File, OpenOptions},
    io::{self, BufReader, BufWriter, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    thread::JoinHandle,
    time::{SystemTime, UNIX_EPOCH},
};
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::EnvFilter;

const INTERNAL_CRATES: &[&str] = &[
    "arcanet_node",
    "arcanet_p2p",
    "arcanet_api",
    "arcanet_ledger",
    "arcanet_import",
    "arcanet_storage",
    "arcanet_core",
    "arcanet_config",
];

/// Build an `EnvFilter` that honors `RUST_LOG` when present, otherwise applies
/// `config.log.level` to ArcaNet crates while clamping noisy third-party
/// dependencies (such as `libp2p_*`) to `warn`.
pub(crate) fn build_env_filter(level: &str) -> EnvFilter {
    if let Ok(env_filter) = EnvFilter::try_from_default_env() {
        return env_filter;
    }
    let expr = build_filter_directive(level);
    EnvFilter::try_new(&expr).unwrap_or_else(|_| EnvFilter::new("info"))
}

fn build_filter_directive(level: &str) -> String {
    let trimmed = level.trim();
    if trimmed.is_empty() {
        return build_filter_directive("info");
    }
    if trimmed.contains('=') || trimmed.contains(',') {
        return trimmed.to_string();
    }
    let normalized = trimmed.to_ascii_lowercase();
    if normalized == "error" || normalized == "off" {
        return normalized;
    }
    let mut parts = vec!["warn".to_string()];
    for crate_name in INTERNAL_CRATES {
        parts.push(format!("{crate_name}={normalized}"));
    }
    parts.join(",")
}

struct LogSinkState {
    path: PathBuf,
    file: File,
    current_bytes: u64,
    max_bytes: u64,
    max_backups: usize,
    compress: bool,
    seq: u64,
    archive_worker: Option<JoinHandle<()>>,
}

struct RotatingLogSinkInner {
    state: Option<Mutex<LogSinkState>>,
    mirror_stdout: bool,
}

/// Thread-safe, atomic-event log sink supporting optional stdout mirroring,
/// size-based log file rotation, background `zstd` compression, and backup
/// retention limits.
#[derive(Clone)]
pub(crate) struct RotatingLogSink(Arc<RotatingLogSinkInner>);

impl RotatingLogSink {
    pub(crate) fn new_file_and_optional_stdout(
        path: PathBuf,
        max_bytes: u64,
        max_backups: usize,
        compress: bool,
        mirror_stdout: bool,
    ) -> io::Result<Self> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        cleanup_stale_tmp_files(&path);
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        let current_bytes = file.metadata().map(|m| m.len()).unwrap_or(0);
        let mut state = LogSinkState {
            path,
            file,
            current_bytes,
            max_bytes,
            max_backups,
            compress,
            seq: 0,
            archive_worker: None,
        };
        if state.max_bytes > 0 && state.current_bytes >= state.max_bytes {
            rotate_locked(&mut state);
        }
        Ok(Self(Arc::new(RotatingLogSinkInner {
            state: Some(Mutex::new(state)),
            mirror_stdout,
        })))
    }

    pub(crate) fn stdout_only() -> Self {
        Self(Arc::new(RotatingLogSinkInner {
            state: None,
            mirror_stdout: true,
        }))
    }

    fn write_event(&self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        if self.0.mirror_stdout {
            let mut out = io::stdout().lock();
            let _ = out.write_all(bytes);
        }
        if let Some(state_mutex) = &self.0.state {
            if let Ok(mut guard) = state_mutex.lock() {
                let _ = guard.file.write_all(bytes);
                guard.current_bytes = guard.current_bytes.saturating_add(bytes.len() as u64);
                if guard.max_bytes > 0 && guard.current_bytes >= guard.max_bytes {
                    rotate_locked(&mut guard);
                }
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn wait_for_archives(&self) {
        if let Some(state_mutex) = &self.0.state {
            if let Ok(mut guard) = state_mutex.lock() {
                if let Some(handle) = guard.archive_worker.take() {
                    let _ = handle.join();
                }
            }
        }
    }
}

pub(crate) struct LogEventWriter<'a> {
    sink: &'a RotatingLogSink,
    buf: Vec<u8>,
}

impl Write for LogEventWriter<'_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.buf.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for LogEventWriter<'_> {
    fn drop(&mut self) {
        if !self.buf.is_empty() {
            self.sink.write_event(&self.buf);
        }
    }
}

impl<'a> MakeWriter<'a> for RotatingLogSink {
    type Writer = LogEventWriter<'a>;

    fn make_writer(&'a self) -> Self::Writer {
        LogEventWriter {
            sink: self,
            buf: Vec::with_capacity(256),
        }
    }
}

fn rotate_locked(state: &mut LogSinkState) {
    let _ = state.file.flush();
    if let Some(prev) = state.archive_worker.take() {
        let _ = prev.join();
    }

    state.seq = state.seq.saturating_add(1);
    let unix_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let base_name = state
        .path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("node.log")
        .to_string();
    let dir = state
        .path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let stamp = format!("{unix_secs:012}-{:04}", state.seq);
    let rotating_path = dir.join(format!("{base_name}.{stamp}.rotating"));

    // Swap file handle with a dummy / closed handle before renaming on Windows.
    let placeholder = match OpenOptions::new().write(true).open(null_device_path()) {
        Ok(file) => file,
        Err(_) => return,
    };
    let old_file = std::mem::replace(&mut state.file, placeholder);
    drop(old_file);

    if fs::rename(&state.path, &rotating_path).is_err() {
        if let Ok(reopened) = OpenOptions::new().create(true).append(true).open(&state.path) {
            state.file = reopened;
        }
        return;
    }

    match OpenOptions::new().create(true).append(true).open(&state.path) {
        Ok(fresh) => {
            state.file = fresh;
            state.current_bytes = 0;
        }
        Err(_) => return,
    }

    let compress = state.compress;
    let max_backups = state.max_backups;
    let archive_name = if compress {
        format!("{base_name}.{stamp}.zst")
    } else {
        format!("{base_name}.{stamp}")
    };
    let archive_path = dir.join(archive_name);

    state.archive_worker = std::thread::Builder::new()
        .name("arcanet-log-rotate".into())
        .spawn(move || {
            let ok = if compress {
                compress_log_file(&rotating_path, &archive_path)
            } else {
                fs::rename(&rotating_path, &archive_path).is_ok()
            };
            if ok {
                prune_old_backups(&dir, &base_name, max_backups);
            }
        })
        .ok();
}

#[cfg(windows)]
fn null_device_path() -> &'static str {
    "NUL"
}

#[cfg(not(windows))]
fn null_device_path() -> &'static str {
    "/dev/null"
}

fn compress_log_file(src: &Path, dst: &Path) -> bool {
    let tmp_dst = dst.with_extension("zst.tmp");
    let result = (|| -> io::Result<()> {
        let input = File::open(src)?;
        let mut reader = BufReader::with_capacity(64 * 1024, input);
        let output = File::create(&tmp_dst)?;
        let writer = BufWriter::with_capacity(64 * 1024, output);
        let mut encoder = zstd::Encoder::new(writer, 3)?;
        io::copy(&mut reader, &mut encoder)?;
        let mut finished = encoder.finish()?;
        finished.flush()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp_dst);
        return false;
    }
    if dst.exists() {
        let _ = fs::remove_file(dst);
    }
    if fs::rename(&tmp_dst, dst).is_err() {
        let _ = fs::remove_file(&tmp_dst);
        return false;
    }
    let _ = fs::remove_file(src);
    true
}

fn cleanup_stale_tmp_files(log_path: &Path) {
    let Some(dir) = log_path.parent() else {
        return;
    };
    let Some(base) = log_path.file_name().and_then(|n| n.to_str()) else {
        return;
    };
    let prefix = format!("{base}.");
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if name_str.starts_with(&prefix) && name_str.ends_with(".tmp") {
            let _ = fs::remove_file(entry.path());
        }
    }
}

fn prune_old_backups(dir: &Path, base_name: &str, max_backups: usize) {
    if max_backups == 0 {
        return;
    }
    let prefix = format!("{base_name}.");
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut backups: Vec<PathBuf> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            let name_str = name.to_str()?;
            if name_str.starts_with(&prefix)
                && !name_str.ends_with(".rotating")
                && !name_str.ends_with(".tmp")
            {
                Some(entry.path())
            } else {
                None
            }
        })
        .collect();
    backups.sort();
    if backups.len() > max_backups {
        let to_remove = backups.len() - max_backups;
        for old in backups.into_iter().take(to_remove) {
            let _ = fs::remove_file(old);
        }
    }
}

/// Initialize global tracing subscriber with noisy-dependency filtering and
/// optional rotating/compressed file logging.
pub(crate) fn init_tracing(config: &Config, write_node_log: bool) {
    let filter = build_env_filter(&config.log.level);
    let log_file = std::env::var_os("ARCANET_LOG_FILE")
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
        .or_else(|| write_node_log.then(|| config.identity.data_dir.join("node.log")));

    let mirror_stdout = std::env::var_os("ARCANET_PARENT_PID").is_none();
    let max_bytes = config.log.max_file_size_mb.saturating_mul(1024 * 1024);

    let sink = match log_file {
        Some(path) => match RotatingLogSink::new_file_and_optional_stdout(
            path,
            max_bytes,
            config.log.max_backups,
            config.log.compress,
            mirror_stdout,
        ) {
            Ok(sink) => sink,
            Err(err) => {
                eprintln!("警告：无法打开日志文件，回退到标准输出: {err}");
                RotatingLogSink::stdout_only()
            }
        },
        None => RotatingLogSink::stdout_only(),
    };

    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(false)
        .with_writer(sink)
        .try_init();
}

/// Record a fatal startup error before tracing initialization (e.g. invalid
/// config) to `ARCANET_LOG_FILE` when launched detached by the desktop GUI.
pub(crate) fn report_early_startup_error(err: &dyn std::fmt::Display) {
    if let Some(path) = std::env::var_os("ARCANET_LOG_FILE").filter(|v| !v.is_empty()) {
        if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
            let _ = writeln!(file, "ERROR arcanet-node startup failed: {err}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filter_directive_clamps_external_deps_to_warn() {
        assert_eq!(
            build_filter_directive("info"),
            "warn,arcanet_node=info,arcanet_p2p=info,arcanet_api=info,arcanet_ledger=info,arcanet_import=info,arcanet_storage=info,arcanet_core=info,arcanet_config=info"
        );
        assert_eq!(build_filter_directive("error"), "error");
        assert_eq!(
            build_filter_directive("debug,libp2p_kad=info"),
            "debug,libp2p_kad=info"
        );
    }

    #[test]
    fn rotating_sink_compresses_and_prunes_old_archives() {
        let dir = std::env::temp_dir().join(format!(
            "arcanet-log-rotate-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let log_path = dir.join("node.log");
        let sink =
            RotatingLogSink::new_file_and_optional_stdout(log_path.clone(), 256, 2, true, false)
                .unwrap();

        let line = "2026-12-26T10:00:00Z INFO arcanet_p2p: sample repeating log payload\n";
        for _ in 0..16 {
            sink.write_event(line.as_bytes());
        }
        sink.wait_for_archives();

        assert!(log_path.exists());
        assert!(fs::metadata(&log_path).unwrap().len() < 256);

        let archives: Vec<PathBuf> = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("node.log.") && n.ends_with(".zst"))
            })
            .collect();
        assert_eq!(archives.len(), 2);

        let decoded = zstd::decode_all(File::open(&archives[0]).unwrap()).unwrap();
        let text = String::from_utf8(decoded).unwrap();
        assert!(text.contains("sample repeating log payload"));
        drop(sink);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rotates_oversized_existing_log_on_startup() {
        let dir = std::env::temp_dir().join(format!(
            "arcanet-log-startup-rotate-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let log_path = dir.join("node.log");
        fs::write(&log_path, vec![b'x'; 512]).unwrap();

        let sink =
            RotatingLogSink::new_file_and_optional_stdout(log_path.clone(), 256, 3, true, false)
                .unwrap();
        sink.wait_for_archives();

        assert_eq!(fs::metadata(&log_path).unwrap().len(), 0);
        let zst_count = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".zst"))
            .count();
        assert_eq!(zst_count, 1);
        drop(sink);
        let _ = fs::remove_dir_all(&dir);
    }
}
