//! OS-backed ownership for a local agent's credential refresh chain.
use fs2::FileExt;
use sha2::{Digest, Sha256};
use std::{
    fs,
    path::{Path, PathBuf},
};

pub const PREPARE_REASON: &str = "local-task-prepare";
pub const RECONCILE_REASON: &str = "local-task-reconcile";

pub struct AccountRunLease {
    _file: fs::File,
    marker: PathBuf,
}
pub struct AccountMutationLease {
    _file: fs::File,
    _transport: fs::File,
}
pub struct AccountTransportLease {
    _file: fs::File,
}

fn lock_contended(error: &std::io::Error) -> bool {
    // Windows uses ERROR_LOCK_VIOLATION, which is not necessarily WouldBlock.
    match (error.raw_os_error(), fs2::lock_contended_error().raw_os_error()) {
        (Some(actual), Some(expected)) => actual == expected,
        _ => false,
    }
}

fn mutation_lock_error(error: std::io::Error, busy_code: &str) -> String {
    if lock_contended(&error) {
        busy_code.to_string()
    } else {
        format!("CODEX_LOCAL_ACCOUNT_LOCK_FAILED:{error}")
    }
}

fn transport_file(root: &Path, account_id: &str) -> Result<fs::File, String> {
    open(root, &format!("model-transport:{account_id}"))
}
pub fn transport_lease(account_id: &str) -> Result<Option<AccountTransportLease>, String> {
    transport_lease_at(&crate::modules::account::get_data_dir()?, account_id)
}
fn transport_lease_at(root: &Path, account_id: &str) -> Result<Option<AccountTransportLease>, String> {
    let file = transport_file(root, account_id)?;
    match FileExt::try_lock_shared(&file) {
        Ok(()) => Ok(Some(AccountTransportLease { _file: file })),
        Err(error) if lock_contended(&error) => Ok(None),
        Err(error) => Err(error.to_string()),
    }
}

/// Credential/identity edits hold a shared lease so a local run cannot claim
/// refresh ownership between a busy check and the actual account write.
pub fn mutation_lease(account_id: &str) -> Result<AccountMutationLease, String> {
    let root = crate::modules::account::get_data_dir()?;
    mutation_lease_at(&root, account_id)
}
fn mutation_lease_at(root: &Path, account_id: &str) -> Result<AccountMutationLease, String> {
    let file = open(root, account_id)?;
    FileExt::try_lock_shared(&file)
        .map_err(|error| mutation_lock_error(error, "CODEX_LOCAL_ACCOUNT_REFRESH_BUSY"))?;
    if marker_alive(&marker_path(root, account_id)) {
        return Err("CODEX_LOCAL_ACCOUNT_REFRESH_BUSY".into());
    }
    let transport = transport_file(root, account_id)?;
    FileExt::try_lock_exclusive(&transport)
        .map_err(|error| mutation_lock_error(error, "CODEX_LOCAL_ACCOUNT_TRANSPORT_BUSY"))?;
    Ok(AccountMutationLease {
        _file: file,
        _transport: transport,
    })
}
impl AccountRunLease {
    pub fn bind_run_directory(&self, directory: &Path) -> Result<(), String> {
        crate::modules::atomic_write::write_string_atomic(
            &self.marker,
            &serde_json::json!({"runDirectory":directory}).to_string(),
        )
    }
}
impl Drop for AccountRunLease {
    fn drop(&mut self) {
        // A host crash releases flock, but the supervisor may still be cleaning
        // up. Keep its marker until its run-owned processes are confirmed gone.
        if !marker_alive(&self.marker) {
            let _ = fs::remove_file(&self.marker);
        }
    }
}
fn marker_path(root: &Path, account_id: &str) -> PathBuf {
    root.join("codex_local_account_leases")
        .join(format!("{:x}.json", Sha256::digest(account_id.as_bytes())))
}
fn marker_alive(marker: &Path) -> bool {
    fs::read(marker)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .and_then(|value| value["runDirectory"].as_str().map(PathBuf::from))
        .is_some_and(|directory| {
            crate::modules::codex_local_tasks::owned_supervisor_alive(&directory)
        })
}

fn open(root: &Path, account_id: &str) -> Result<fs::File, String> {
    let directory = root.join("codex_local_account_leases");
    fs::create_dir_all(&directory).map_err(|e| e.to_string())?;
    let name = format!("{:x}.lock", Sha256::digest(account_id.as_bytes()));
    fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(directory.join(name))
        .map_err(|e| e.to_string())
}

pub fn try_acquire_at(root: &Path, account_id: &str) -> Result<Option<AccountRunLease>, String> {
    let file = open(root, account_id)?;
    match FileExt::try_lock_exclusive(&file) {
        Ok(()) => {
            let marker = marker_path(root, account_id);
            if marker_alive(&marker) {
                return Ok(None);
            }
            Ok(Some(AccountRunLease {
                _file: file,
                marker,
            }))
        }
        Err(error) if lock_contended(&error) => Ok(None),
        Err(error) => Err(error.to_string()),
    }
}

pub fn try_acquire(account_id: &str) -> Result<Option<AccountRunLease>, String> {
    try_acquire_at(&crate::modules::account::get_data_dir()?, account_id)
}

pub fn busy(account_id: &str) -> Result<bool, String> {
    Ok(try_acquire(account_id)?.is_none())
}

pub fn check_refresh_owner(account_id: &str, reason: &str) -> Result<(), String> {
    if !matches!(reason, PREPARE_REASON | RECONCILE_REASON) && busy(account_id)? {
        return Err("CODEX_LOCAL_ACCOUNT_REFRESH_BUSY".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contention_uses_the_native_error_code_and_preserves_other_failures() {
        let busy = fs2::lock_contended_error();
        assert!(lock_contended(&busy));
        assert_eq!(mutation_lock_error(busy, "fixture-busy"), "fixture-busy");
        // Matching only ErrorKind would incorrectly classify this synthetic I/O error.
        let other = std::io::Error::new(fs2::lock_contended_error().kind(), "fixture I/O failure");
        assert!(!lock_contended(&other));
        assert_eq!(mutation_lock_error(other, "fixture-busy"),
            "CODEX_LOCAL_ACCOUNT_LOCK_FAILED:fixture I/O failure");
        #[cfg(windows)]
        assert!(lock_contended(&std::io::Error::from_raw_os_error(33)));
    }

    #[test]
    fn transport_reader_waits_for_an_identity_edit_and_recovers_after_release() {
        let root = tempfile::tempdir().unwrap();
        let edit = mutation_lease_at(root.path(), "fixture-account").unwrap();
        assert!(transport_lease_at(root.path(), "fixture-account").unwrap().is_none());
        drop(edit);
        assert!(transport_lease_at(root.path(), "fixture-account").unwrap().is_some());
    }

    #[test]
    fn transport_process_fixture() {
        use std::io::{Read, Write};
        let Some(root) = std::env::var_os("COCKPIT_LEASE_TEST_FIXTURE_ROOT") else {
            return;
        };
        let _transport = transport_lease_at(Path::new(&root), "fixture-account")
            .unwrap().unwrap();
        println!("COCKPIT_LEASE_READY");
        std::io::stdout().flush().unwrap();
        // The parent closes stdin to release the lease.
        let _ = std::io::stdin().read(&mut [0u8; 1]);
    }

    #[test]
    fn another_process_transport_blocks_edits_then_releases_without_deleting_lock_files() {
        use std::io::BufRead;
        use std::process::{Command, Stdio};
        struct FixtureChild(std::process::Child);
        impl Drop for FixtureChild {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let root = tempfile::tempdir().unwrap();
        let mut child = FixtureChild(Command::new(std::env::current_exe().unwrap())
            .args(["modules::codex_local_account_lease::tests::transport_process_fixture",
                "--exact", "--nocapture", "--test-threads=1"])
            .env("COCKPIT_LEASE_TEST_FIXTURE_ROOT", root.path())
            .stdin(Stdio::piped()).stdout(Stdio::piped())
            .spawn().unwrap());
        let stdout = child.0.stdout.take().unwrap();
        let (send, receive) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || {
            for line in std::io::BufReader::new(stdout).lines() {
                if line.unwrap().ends_with("COCKPIT_LEASE_READY") {
                    let _ = send.send(());
                }
            }
        });
        let ready = receive.recv_timeout(std::time::Duration::from_secs(10));
        assert!(ready.is_ok(), "The fixture process did not acquire its lease: {ready:?}");
        assert!(matches!(mutation_lease_at(root.path(), "fixture-account"),
            Err(error) if error == "CODEX_LOCAL_ACCOUNT_TRANSPORT_BUSY"));
        assert!(mutation_lease_at(root.path(), "different-account").is_ok());
        drop(child.0.stdin.take());
        assert!(child.0.wait().unwrap().success());
        reader.join().unwrap();
        assert!(mutation_lease_at(root.path(), "fixture-account").is_ok());
        assert!(root.path().join("codex_local_account_leases").is_dir());
    }

    #[test]
    fn model_transport_blocks_identity_edits_without_owning_refresh_chain() {
        let root = tempfile::tempdir().unwrap();
        let transport = transport_file(root.path(), "fixture-account").unwrap();
        FileExt::try_lock_shared(&transport).unwrap();
        assert!(mutation_lease_at(root.path(), "fixture-account").is_err());
        assert!(try_acquire_at(root.path(), "fixture-account")
            .unwrap()
            .is_some());
        drop(transport);
        assert!(mutation_lease_at(root.path(), "fixture-account").is_ok());
    }

    #[test]
    fn ownership_has_no_age_based_takeover_and_releases_on_drop() {
        let temp = tempfile::tempdir().unwrap();
        let lease = try_acquire_at(temp.path(), "../account").unwrap().unwrap();
        assert!(try_acquire_at(temp.path(), "../account").unwrap().is_none());
        assert!(try_acquire_at(temp.path(), "different").unwrap().is_some());
        drop(lease);
        assert!(try_acquire_at(temp.path(), "../account").unwrap().is_some());
        assert!(!temp.path().join("account").exists());
    }
    #[test]
    fn identity_mutations_and_runs_cannot_overlap_but_cached_reads_need_no_lease() {
        let temp = tempfile::tempdir().unwrap();
        let edit = mutation_lease_at(temp.path(), "account").unwrap();
        assert!(try_acquire_at(temp.path(), "account").unwrap().is_none());
        drop(edit);
        let run = try_acquire_at(temp.path(), "account").unwrap().unwrap();
        assert!(mutation_lease_at(temp.path(), "account").is_err());
        assert!(mutation_lease_at(temp.path(), "other").is_ok());
        drop(run);
        assert!(mutation_lease_at(temp.path(), "account").is_ok());
    }
}
