//! Persistent disk logging (`tracing` + UI log tee) under `%LOCALAPPDATA%\rdp-workbench\logs\`.

use std::fs::{File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt::MakeWriter;

/// Resolves the application data directory (`%LOCALAPPDATA%\rdp-workbench` on Windows,
/// or `./.rdp-workbench` as a portable fallback).
pub fn app_data_dir() -> PathBuf {
    if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
        let trimmed = local_app_data.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed).join("rdp-workbench");
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            return parent.join(".rdp-workbench");
        }
    }
    PathBuf::from(".rdp-workbench")
}

/// Returns today's `YYYYMMDD` stamp in local time (Windows) or UTC fallback.
fn current_date_stamp() -> String {
    #[cfg(windows)]
    {
        #[repr(C)]
        #[allow(non_snake_case)]
        struct SystemTime {
            wYear: u16,
            wMonth: u16,
            wDayOfWeek: u16,
            wDay: u16,
            wHour: u16,
            wMinute: u16,
            wSecond: u16,
            wMilliseconds: u16,
        }
        unsafe extern "system" {
            fn GetLocalTime(lpSystemTime: *mut SystemTime);
        }
        let mut st = SystemTime {
            wYear: 0,
            wMonth: 0,
            wDayOfWeek: 0,
            wDay: 0,
            wHour: 0,
            wMinute: 0,
            wSecond: 0,
            wMilliseconds: 0,
        };
        unsafe {
            GetLocalTime(&mut st);
        }
        return format!("{:04}{:02}{:02}", st.wYear, st.wMonth, st.wDay);
    }

    #[cfg(not(windows))]
    {
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        format!("{}", secs / 86400)
    }
}

/// Thread-safe handle to the active disk log file.
#[derive(Clone)]
pub struct DiskLogSink {
    file: Option<Arc<Mutex<BufWriter<File>>>>,
    log_path: PathBuf,
    log_dir: PathBuf,
}

impl DiskLogSink {
    pub fn open_default() -> Self {
        let log_dir = app_data_dir().join("logs");
        Self::open_in_dir(log_dir)
    }

    pub fn open_in_dir(log_dir: PathBuf) -> Self {
        let log_path = log_dir.join(format!("rdp-app-{}.log", current_date_stamp()));
        let file = std::fs::create_dir_all(&log_dir)
            .ok()
            .and_then(|()| {
                OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&log_path)
                    .ok()
            })
            .map(|f| Arc::new(Mutex::new(BufWriter::new(f))));

        Self {
            file,
            log_path,
            log_dir,
        }
    }

    pub fn log_path(&self) -> &Path {
        &self.log_path
    }

    pub fn log_dir(&self) -> &Path {
        &self.log_dir
    }

    pub fn is_persisted(&self) -> bool {
        self.file.is_some()
    }
}

pub struct TeeWriter {
    file: Option<Arc<Mutex<BufWriter<File>>>>,
}

impl Write for TeeWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let _ = io::stderr().write_all(buf);
        if let Some(file) = &self.file {
            if let Ok(mut guard) = file.lock() {
                let _ = guard.write_all(buf);
                if buf.contains(&b'\n') {
                    let _ = guard.flush();
                }
            }
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        let _ = io::stderr().flush();
        if let Some(file) = &self.file {
            if let Ok(mut guard) = file.lock() {
                let _ = guard.flush();
            }
        }
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for DiskLogSink {
    type Writer = TeeWriter;

    fn make_writer(&'a self) -> Self::Writer {
        TeeWriter {
            file: self.file.clone(),
        }
    }
}

/// Initializes global `tracing_subscriber` writing to both `stderr` and disk.
pub fn init_logging() -> DiskLogSink {
    let sink = DiskLogSink::open_default();
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));

    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(false)
        .with_writer(sink.clone())
        .try_init();

    sink
}

/// Opens the log directory in Windows Explorer (no-op on non-Windows).
pub fn open_log_directory(dir: &Path) {
    #[cfg(windows)]
    {
        let _ = std::fs::create_dir_all(dir);
        let _ = std::process::Command::new("explorer.exe").arg(dir).spawn();
    }
    #[cfg(not(windows))]
    {
        let _ = dir;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disk_log_sink_writes_to_file() {
        let temp_dir = std::env::temp_dir().join(format!(
            "rdp-log-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let sink = DiskLogSink::open_in_dir(temp_dir.clone());
        assert!(sink.is_persisted());

        {
            let mut w = sink.make_writer();
            w.write_all(b"hello disk log\n").unwrap();
            w.flush().unwrap();
        }

        let content = std::fs::read_to_string(sink.log_path()).unwrap();
        assert!(content.contains("hello disk log"));
        let _ = std::fs::remove_dir_all(&temp_dir);
    }
}
