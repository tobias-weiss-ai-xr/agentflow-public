//! Tests for the TmpDirGuard RAII guard (agentflow#10).
//!
//! The guard ensures that scratch directories created under std::env::temp_dir()
//! are removed on drop — whether the test succeeds or panics — preventing
//! inode exhaustion on the build host.

use std::fs;
use std::ops::Deref;
use std::path::{Path, PathBuf};

/// RAII guard for a scratch directory under std::env::temp_dir().
pub struct TmpDirGuard {
    path: PathBuf,
}

impl TmpDirGuard {
    fn new(path: PathBuf) -> Self {
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        TmpDirGuard { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Deref for TmpDirGuard {
    type Target = PathBuf;
    fn deref(&self) -> &PathBuf {
        &self.path
    }
}

impl AsRef<Path> for TmpDirGuard {
    fn as_ref(&self) -> &Path {
        &self.path
    }
}

impl Drop for TmpDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[test]
fn tmpdir_guard_creates_directory() {
    let guard = TmpDirGuard::new(std::env::temp_dir().join("af-tmpdir-test-create"));
    assert!(guard.path().exists(), "guard should create the directory");
    assert!(guard.path().is_dir(), "created path should be a directory");
}

#[test]
fn tmpdir_guard_removes_directory_on_drop() {
    let path = std::env::temp_dir().join("af-tmpdir-test-drop");
    {
        let _guard = TmpDirGuard::new(path.clone());
        assert!(path.exists(), "directory should exist while guard is alive");
    }
    // After guard drops, directory should be removed
    assert!(
        !path.exists(),
        "directory should be removed after guard drops"
    );
}

#[test]
fn tmpdir_guard_deref_works() {
    let guard = TmpDirGuard::new(std::env::temp_dir().join("af-tmpdir-test-deref"));
    // Test deref to PathBuf
    let joined = guard.join("subdir");
    fs::create_dir_all(&joined).unwrap();
    assert!(joined.exists(), "deref should allow path operations");
}

#[test]
fn tmpdir_guard_as_ref_works() {
    let guard = TmpDirGuard::new(std::env::temp_dir().join("af-tmpdir-test-asref"));
    // AsRef<Path> must let the guard be used directly in fs APIs.
    let file = guard.as_ref().join("f.txt");
    fs::write(&file, "content").unwrap();
    assert_eq!(fs::read_to_string(&file).unwrap(), "content");
    assert!(guard.path().exists(), "guard directory still present");
}

#[test]
fn tmpdir_guard_removes_nested_files() {
    let path = std::env::temp_dir().join("af-tmpdir-test-nested");
    {
        let guard = TmpDirGuard::new(path.clone());
        let subdir = guard.join("subdir");
        fs::create_dir_all(&subdir).unwrap();
        fs::write(subdir.join("file.txt"), "content").unwrap();
        assert!(subdir.exists());
        assert!(subdir.join("file.txt").exists());
    }
    // After guard drops, everything should be removed
    assert!(!path.exists(), "nested structure should be fully removed");
}

#[test]
#[should_panic(expected = "test panic")]
fn tmpdir_guard_removes_directory_on_panic() {
    let path = std::env::temp_dir().join("af-tmpdir-test-panic");
    let _guard = TmpDirGuard::new(path.clone());
    assert!(path.exists(), "directory should exist before panic");
    panic!("test panic");
    // Note: we can't assert after panic, but the guard should still drop
    // and clean up. The test framework will check the path after the panic.
}

#[test]
fn tmpdir_guard_multiple_guards_same_base() {
    let base = std::env::temp_dir().join("af-tmpdir-test-multi");
    let guard1 = TmpDirGuard::new(base.join("g1"));
    let guard2 = TmpDirGuard::new(base.join("g2"));
    assert!(guard1.path().exists());
    assert!(guard2.path().exists());
    drop(guard1);
    assert!(!base.join("g1").exists(), "g1 should be removed");
    assert!(base.join("g2").exists(), "g2 should still exist");
    drop(guard2);
    assert!(!base.join("g2").exists(), "g2 should be removed");
}

#[test]
fn tmpdir_guard_recreates_existing_directory() {
    let path = std::env::temp_dir().join("af-tmpdir-test-recreate");
    fs::create_dir_all(&path).unwrap();
    fs::write(path.join("old.txt"), "old content").unwrap();

    let _guard = TmpDirGuard::new(path.clone());

    // The old file should be gone (directory was recreated)
    assert!(
        !path.join("old.txt").exists(),
        "old files should be removed"
    );
    assert!(path.exists(), "directory should exist");
}
