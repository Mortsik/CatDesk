//! Durable records for command jobs (docs/command-job-durability.md).
//!
//! One JSON file per job, written atomically at job start and at the terminal
//! transition. Persistence is best-effort: store failures are diagnostic-only
//! and must never prevent command execution.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

use serde::{Deserialize, Serialize};

use crate::command_jobs::CommandJobState;

const JOB_RECORD_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Serialize, Deserialize)]
pub struct JobRecord {
    pub schema_version: u32,
    pub job_id: String,
    pub command: String,
    pub cwd: String,
    pub workspace_root: String,
    #[serde(default)]
    pub owner_session: Option<String>,
    /// Sandbox setting the job was accepted under; a recovered Queued job is
    /// launched again and must keep it. Records written before the setting
    /// existed ran sandboxed.
    #[serde(default = "default_sandbox_enabled")]
    pub sandbox_enabled: bool,
    pub timeout_ms: u64,
    pub started_at_ms: u64,
    pub state: CommandJobState,
    pub exit_code: Option<i32>,
    pub finished_at_ms: Option<u64>,
    pub elapsed_ms: Option<u64>,
}

fn default_sandbox_enabled() -> bool {
    true
}

#[derive(Clone, Debug, Default)]
pub struct JobStore {
    dir: Option<Arc<PathBuf>>,
}

impl JobStore {
    pub fn open(dir: PathBuf) -> Self {
        Self {
            dir: Some(Arc::new(dir)),
        }
    }

    pub fn disabled() -> Self {
        Self { dir: None }
    }

    pub fn default_dir() -> Option<PathBuf> {
        crate::state::user_home_dir()
            .ok()
            .map(|home| home.join(".catdesk").join("jobs"))
    }

    pub fn write(&self, record: &JobRecord) {
        let Some(dir) = self.dir.as_deref() else {
            return;
        };
        let result = ensure_private_dir(dir).and_then(|()| {
            let final_path = dir.join(format!("{}.json", record.job_id));
            let tmp_path = dir.join(format!("{}.json.tmp", record.job_id));
            let payload = serde_json::to_vec(record).map_err(std::io::Error::other)?;
            write_private_file(&tmp_path, &payload)?;
            replace_file(&tmp_path, &final_path)
        });
        if result.is_err() {
            crate::diagnostics::event("job_store_write_failed");
        }
    }

    pub fn read_all(&self) -> Vec<JobRecord> {
        let Some(dir) = self.dir.as_deref() else {
            return Vec::new();
        };
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(_) => return Vec::new(),
        };
        let mut records = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }
            match Self::parse(&path) {
                Some(record) => records.push(record),
                None => {
                    let _ = replace_file(&path, &path.with_extension("json.corrupt"));
                    crate::diagnostics::event("job_store_record_corrupt");
                }
            }
        }
        records
    }

    pub fn remove(&self, job_id: &str) {
        let Some(dir) = self.dir.as_deref() else {
            return;
        };
        let _ = std::fs::remove_file(dir.join(format!("{job_id}.json")));
    }

    fn parse(path: &Path) -> Option<JobRecord> {
        let bytes = std::fs::read(path).ok()?;
        let record: JobRecord = serde_json::from_slice(&bytes).ok()?;
        (record.schema_version == JOB_RECORD_SCHEMA_VERSION).then_some(record)
    }
}

#[cfg(not(windows))]
fn replace_file(source: &Path, destination: &Path) -> std::io::Result<()> {
    std::fs::rename(source, destination)
}

#[cfg(windows)]
fn replace_file(source: &Path, destination: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{
        MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
    };

    let source: Vec<u16> = source
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let destination: Vec<u16> = destination
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let result = unsafe {
        MoveFileExW(
            source.as_ptr(),
            destination.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if result == 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn ensure_private_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    Ok(())
}

fn write_private_file(path: &Path, payload: &[u8]) -> std::io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options.open(path)?;
    #[cfg(unix)]
    file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    file.write_all(payload)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_store() -> (JobStore, PathBuf) {
        let dir = std::env::temp_dir().join(format!("catdesk-jobstore-{}", uuid::Uuid::new_v4()));
        (JobStore::open(dir.clone()), dir)
    }

    fn sample_record(state: CommandJobState) -> JobRecord {
        JobRecord {
            schema_version: 1,
            job_id: "job-1".into(),
            command: "sleep 1".into(),
            cwd: "/w".into(),
            workspace_root: "/w".into(),
            owner_session: None,
            sandbox_enabled: false,
            timeout_ms: 60_000,
            started_at_ms: 1_000,
            state,
            exit_code: Some(0),
            finished_at_ms: Some(2_000),
            elapsed_ms: Some(1_000),
        }
    }

    #[test]
    fn record_keeps_its_sandbox_setting_and_legacy_records_default_to_sandboxed() {
        let (store, dir) = temp_store();
        store.write(&sample_record(CommandJobState::Queued));
        let records = store.read_all();
        assert_eq!(records.len(), 1);
        assert!(!records[0].sandbox_enabled);

        let mut legacy =
            serde_json::to_value(sample_record(CommandJobState::Queued)).expect("serialize record");
        let object = legacy.as_object_mut().expect("record object");
        let key = object
            .keys()
            .find(|key| key.to_ascii_lowercase().replace('_', "") == "sandboxenabled")
            .cloned()
            .expect("serialized sandbox field");
        object.remove(&key);
        let legacy: JobRecord = serde_json::from_value(legacy).expect("parse legacy record");
        assert!(legacy.sandbox_enabled);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn record_roundtrip_through_disk() {
        let (store, dir) = temp_store();
        store.write(&sample_record(CommandJobState::Succeeded));
        let records = store.read_all();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].job_id, "job-1");
        assert_eq!(records[0].state, CommandJobState::Succeeded);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn second_write_replaces_existing_record() {
        let (store, dir) = temp_store();
        store.write(&sample_record(CommandJobState::Running));
        store.write(&sample_record(CommandJobState::Succeeded));

        let records = store.read_all();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].state, CommandJobState::Succeeded);
        assert_eq!(records[0].exit_code, Some(0));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn write_leaves_no_temp_file() {
        let (store, dir) = temp_store();
        store.write(&sample_record(CommandJobState::Running));
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .expect("read dir")
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_name().to_string_lossy().contains(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "temp files left behind");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn corrupt_record_is_renamed_aside_and_skipped() {
        let (store, dir) = temp_store();
        std::fs::create_dir_all(&dir).expect("create dir");
        std::fs::write(dir.join("bad.json"), b"{ not json").expect("write bad record");
        store.write(&sample_record(CommandJobState::Running));
        let records = store.read_all();
        assert_eq!(records.len(), 1);
        assert!(dir.join("bad.json.corrupt").exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn disabled_store_is_noop() {
        let store = JobStore::disabled();
        store.write(&sample_record(CommandJobState::Running));
        assert!(store.read_all().is_empty());
        store.remove("job-1");
    }

    #[test]
    fn missing_directory_reads_empty() {
        let dir = std::env::temp_dir().join(format!("catdesk-jobstore-{}", uuid::Uuid::new_v4()));
        let store = JobStore::open(dir.clone());
        assert!(store.read_all().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn persisted_job_records_are_private() {
        use std::os::unix::fs::PermissionsExt;

        let (store, dir) = temp_store();
        store.write(&sample_record(CommandJobState::Succeeded));

        let dir_mode = std::fs::metadata(&dir)
            .expect("job store directory")
            .permissions()
            .mode()
            & 0o777;
        let file_mode = std::fs::metadata(dir.join("job-1.json"))
            .expect("job record")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700, "job store directory must be private");
        assert_eq!(file_mode, 0o600, "job record may contain command arguments");

        let _ = std::fs::remove_dir_all(dir);
    }
}
