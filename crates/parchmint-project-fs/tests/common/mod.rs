use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

#[cfg(windows)]
pub fn symlink_privilege_missing(error: &std::io::Error) -> bool {
    error.raw_os_error() == Some(1314) || error.kind() == std::io::ErrorKind::PermissionDenied
}

// Junctions exercise directory reparse checks on Windows accounts that cannot
// create symbolic links. Pass paths as data, including spaces and quotes.
#[cfg(windows)]
pub fn junction(original: &Path, link: &Path) -> std::io::Result<()> {
    let result = std::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command",
            "New-Item -ItemType Junction -Path $env:PM_TEST_LINK -Target $env:PM_TEST_TARGET -ErrorAction Stop | Out-Null"])
        .env("PM_TEST_LINK", link)
        .env("PM_TEST_TARGET", original)
        .output()?;
    if result.status.success() {
        Ok(())
    } else {
        Err(std::io::Error::other(
            String::from_utf8_lossy(&result.stderr).into_owned(),
        ))
    }
}

pub struct TestDir(PathBuf);

impl TestDir {
    pub fn new(label: &str) -> Self {
        let sequence = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let path = fs::canonicalize(std::env::temp_dir())
            .expect("temporary directory should resolve")
            .join(format!(
                "parchmint-project-fs-{label}-{pid}-{sequence}",
                pid = std::process::id()
            ));
        fs::create_dir(&path).expect("test root should be created");
        Self(path)
    }

    pub fn join(&self, path: impl AsRef<Path>) -> PathBuf {
        self.0.join(path)
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
