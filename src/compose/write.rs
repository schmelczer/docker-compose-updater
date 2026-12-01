use anyhow::{ensure, Context, Result};
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::Path;
use tempfile::NamedTempFile;

/// Lock the existing file through replacement. Writers that opened an older inode
/// must verify its identity after acquiring their lock.
pub(super) fn replace(path: &Path, original: &str, content: &str) -> Result<()> {
    let parent = path
        .parent()
        .context("Compose file has no parent directory")?;
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .context("Could not open Compose file before writing; update skipped")?;
    file.try_lock()
        .context("Compose file is busy; update skipped")?;
    let metadata = file.metadata()?;
    let mut staged = NamedTempFile::new_in(parent)?;
    staged.write_all(content.as_bytes())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::{fchown, MetadataExt};
        let tmp = staged.as_file().metadata()?;
        if metadata.uid() != tmp.uid() || metadata.gid() != tmp.gid() {
            fchown(staged.as_file(), Some(metadata.uid()), Some(metadata.gid()))
                .context("Could not preserve Compose file ownership")?;
        }
    }
    #[cfg(target_os = "linux")]
    copy_attributes(&file, staged.as_file())
        .context("Could not preserve Compose file attributes")?;
    staged.as_file().set_permissions(metadata.permissions())?;
    staged.as_file().sync_all()?;
    let mut current = String::new();
    file.read_to_string(&mut current)?;
    let locked = same_file::Handle::from_file(file)?;
    ensure!(
        path.canonicalize()? == path
            && same_file::Handle::from_path(path)? == locked
            && current == original,
        "Compose file changed during registry lookups; update skipped, retry on the next run"
    );
    staged
        .persist(path)
        .context("Could not atomically replace Compose file")?;
    #[cfg(unix)]
    fs::File::open(parent)
        .and_then(|dir| dir.sync_all())
        .context("Compose file was replaced but its directory could not be synced")?;
    Ok(())
}

#[cfg(target_os = "linux")]
fn copy_attributes(source: &fs::File, target: &fs::File) -> std::io::Result<()> {
    use xattr::FileExt;
    // A temporary file can inherit its own ACL or security label from the directory.
    for name in target.list_xattr()? {
        if source.get_xattr(&name)?.is_none() {
            target.remove_xattr(&name)?;
        }
    }
    for name in source.list_xattr()? {
        if let Some(value) = source.get_xattr(&name)? {
            if target.get_xattr(&name)?.as_ref() != Some(&value) {
                target.set_xattr(&name, &value)?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conflicting_writers_leave_the_original_and_release_the_lock() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().canonicalize().unwrap().join("compose.yml");
        fs::write(&path, "original").unwrap();
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        lock.try_lock().unwrap();
        assert!(replace(&path, "original", "new").is_err());
        drop(lock);
        assert!(replace(&path, "outdated", "new").is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "original");
        replace(&path, "original", "new").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "new");
        assert_eq!(temp.path().read_dir().unwrap().count(), 1);
    }
}
