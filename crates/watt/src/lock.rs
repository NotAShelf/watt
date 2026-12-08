use std::{
  error::Error,
  fmt,
  fs::{
    self,
    File,
    OpenOptions,
    TryLockError,
  },
  io::Write as _,
  ops,
  os::unix::fs::{
    DirBuilderExt,
    OpenOptionsExt,
  },
  path::{
    Path,
    PathBuf,
  },
  process,
  thread,
};

#[cfg(not(unix))]
compile_error!("watt is only supported on Unix-like systems");

pub struct LockFile {
  lock: File,
  path: PathBuf,
}

#[derive(Debug)]
pub struct LockFileError {
  pub path:    PathBuf,
  pub message: Option<String>,
}

impl fmt::Display for LockFileError {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    write!(
      f,
      "failed to acquire lock on {path}",
      path = self.path.display(),
    )?;
    if let Some(message) = &self.message {
      write!(f, ": {message}")?;
    }
    Ok(())
  }
}

impl Error for LockFileError {}

fn read_lock_pid(path: &Path) -> Option<u32> {
  fs::read_to_string(path)
    .ok()
    .and_then(|s| s.trim().parse().ok())
}

fn lock_contention_message(lock_path: &Path) -> String {
  let message = read_lock_pid(lock_path).map_or_else(
    || "another instance is running".to_string(),
    |pid| format!("another instance is running (pid {pid})"),
  );
  log::error!(
    "{message} (lock held on {path})",
    path = lock_path.display()
  );
  message
}

impl ops::Deref for LockFile {
  type Target = File;

  fn deref(&self) -> &Self::Target {
    &self.lock
  }
}

impl ops::DerefMut for LockFile {
  fn deref_mut(&mut self) -> &mut Self::Target {
    &mut self.lock
  }
}

impl Drop for LockFile {
  #[expect(
    clippy::panic,
    reason = "Unlock failure violates the guard's contract and cannot be \
              returned from Drop"
  )]
  fn drop(&mut self) {
    // Release the lock even if a duplicated file handle outlives the guard.
    if let Err(error) = self.lock.unlock()
      && !thread::panicking()
    {
      panic!("failed to release lock: {error}");
    }
  }
}

impl LockFile {
  #[must_use]
  pub fn path(&self) -> &Path {
    &self.path
  }

  /// Acquires an exclusive lock and writes the current process ID to it.
  ///
  /// # Errors
  ///
  /// Returns [`LockFileError`] if the file is already locked, or if creating
  /// the directory, opening or locking the file, or updating the stored
  /// process ID fails.
  pub fn acquire(lock_path: &Path) -> Result<Self, LockFileError> {
    if let Some(parent) = lock_path.parent()
      && !parent.exists()
    {
      fs::DirBuilder::new()
        .mode(0o755)
        .recursive(true)
        .create(parent)
        .map_err(|error| {
          log::error!(
            "failed to create lock directory {parent}: {error}",
            parent = parent.display(),
          );
          LockFileError {
            path:    lock_path.to_owned(),
            message: Some(format!(
              "cannot create directory {parent}: {error}",
              parent = parent.display(),
            )),
          }
        })?;
    }

    let mut lock = OpenOptions::new()
      .create(true)
      .truncate(false)
      .read(true)
      .write(true)
      .mode(0o600)
      .open(lock_path)
      .map_err(|error| {
        log::error!(
          "failed to open lock file at {path}: {error}",
          path = lock_path.display(),
        );
        LockFileError {
          path:    lock_path.to_owned(),
          message: Some(error.to_string()),
        }
      })?;

    lock.try_lock().map_err(|error| {
      let message = match error {
        TryLockError::WouldBlock => lock_contention_message(lock_path),
        TryLockError::Error(error) => {
          log::error!("failed to acquire lock: {error}");
          error.to_string()
        },
      };

      LockFileError {
        path:    lock_path.to_owned(),
        message: Some(message),
      }
    })?;

    lock.set_len(0).map_err(|error| {
      log::error!(
        "failed to truncate lock file at {path}: {error}",
        path = lock_path.display(),
      );
      LockFileError {
        path:    lock_path.to_owned(),
        message: Some(error.to_string()),
      }
    })?;

    write!(lock, "{}", process::id()).map_err(|error| {
      log::error!(
        "failed to write PID to lock file at {path}: {error}",
        path = lock_path.display(),
      );
      LockFileError {
        path:    lock_path.to_owned(),
        message: Some(error.to_string()),
      }
    })?;

    lock.flush().map_err(|error| {
      log::error!(
        "failed to flush lock file at {path}: {error}",
        path = lock_path.display(),
      );
      LockFileError {
        path:    lock_path.to_owned(),
        message: Some(error.to_string()),
      }
    })?;

    Ok(Self {
      lock,
      path: lock_path.to_owned(),
    })
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn lock_reports_owner_and_releases_on_drop() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("lock");
    let lock = LockFile::acquire(&path).unwrap();
    let duplicate = lock.try_clone().unwrap();
    let error = LockFile::acquire(&path)
      .err()
      .expect("lock is already held");
    assert_eq!(
      error.message.unwrap(),
      format!("another instance is running (pid {})", process::id())
    );
    drop(lock);
    let _lock = LockFile::acquire(&path).unwrap();
    drop(duplicate);
  }
}
