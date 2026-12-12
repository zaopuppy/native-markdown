use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use tempfile::NamedTempFile;

const RECOVERY_FILE: &str = "native-markdown-recovery.md";
const RECOVERY_DEBOUNCE: Duration = Duration::from_millis(900);

#[derive(Debug, PartialEq, Eq)]
pub enum SaveOutcome {
    Written,
    Unchanged,
}

pub struct Document {
    pub content: String,
    pub path: Option<PathBuf>,
    saved_content: String,
    last_recovery_write: Instant,
}

impl Default for Document {
    fn default() -> Self {
        Self {
            content: String::new(),
            path: None,
            saved_content: String::new(),
            last_recovery_write: Instant::now(),
        }
    }
}

impl Document {
    pub fn new_document() -> Self {
        Self {
            content: "# Untitled\n\n".to_owned(),
            path: None,
            saved_content: String::new(),
            last_recovery_write: Instant::now(),
        }
    }

    pub fn open(path: PathBuf) -> io::Result<Self> {
        let path = std::path::absolute(path)?;
        #[cfg(windows)]
        let path = {
            use std::path::{Component, Prefix};
            let mut components = path.components();
            let mut normalized = match components.next() {
                Some(Component::Prefix(prefix)) => match prefix.kind() {
                    Prefix::VerbatimDisk(drive) => PathBuf::from(format!("{}:\\", drive as char)),
                    Prefix::VerbatimUNC(server, share) => {
                        let mut root = std::ffi::OsString::from("\\\\");
                        root.push(server);
                        root.push("\\");
                        root.push(share);
                        PathBuf::from(root)
                    }
                    _ => PathBuf::from(prefix.as_os_str()),
                },
                _ => PathBuf::new(),
            };
            for component in components {
                normalized.push(component.as_os_str());
            }
            normalized
        };
        let content = fs::read_to_string(&path)?;
        Ok(Self {
            saved_content: content.clone(),
            content,
            path: Some(path),
            last_recovery_write: Instant::now(),
        })
    }

    pub fn recover() -> io::Result<Self> {
        let content = fs::read_to_string(Self::recovery_path())?;
        Ok(Self {
            content,
            path: None,
            saved_content: String::new(),
            last_recovery_write: Instant::now(),
        })
    }

    pub fn is_empty(&self) -> bool {
        self.path.is_none() && self.content.is_empty()
    }

    pub fn is_dirty(&self) -> bool {
        self.content != self.saved_content
    }

    pub fn display_name(&self) -> String {
        self.path
            .as_deref()
            .and_then(Path::file_name)
            .and_then(|name| name.to_str())
            .unwrap_or(if self.is_empty() {
                "No document"
            } else {
                "Untitled.md"
            })
            .to_owned()
    }

    pub fn save(&mut self) -> io::Result<SaveOutcome> {
        let path = self
            .path
            .clone()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "document has no file path"))?;
        // Compare with the in-memory open/save baseline; do not read or stat the file.
        if !self.is_dirty() {
            return Ok(SaveOutcome::Unchanged);
        }
        self.write_to(path)?;
        Ok(SaveOutcome::Written)
    }

    pub fn save_as(&mut self, path: PathBuf) -> io::Result<()> {
        let migration = self
            .path
            .as_deref()
            .map(|old| crate::paste::Migration::prepare(&self.content, old, &path))
            .transpose()?;
        self.write_to(path)?;
        if let Some(migration) = migration {
            migration.commit();
        }
        Ok(())
    }

    fn write_to(&mut self, path: PathBuf) -> io::Result<()> {
        atomic_write(&path, self.content.as_bytes())?;
        self.path = Some(path);
        self.saved_content.clone_from(&self.content);
        Self::clear_recovery();
        Ok(())
    }

    pub fn maybe_write_recovery(&mut self) -> io::Result<()> {
        if !self.is_dirty() || self.last_recovery_write.elapsed() < RECOVERY_DEBOUNCE {
            return Ok(());
        }

        atomic_write(&Self::recovery_path(), self.content.as_bytes())?;
        self.last_recovery_write = Instant::now();
        Ok(())
    }

    pub fn recovery_exists() -> bool {
        Self::recovery_path().is_file()
    }

    pub fn clear_recovery() {
        let path = Self::recovery_path();
        if path.is_file() {
            let _ = fs::remove_file(path);
        }
    }

    fn recovery_path() -> PathBuf {
        std::env::temp_dir().join(RECOVERY_FILE)
    }
}

pub(crate) fn atomic_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let mut temporary = NamedTempFile::new_in(parent)?;
    temporary.write_all(bytes)?;
    temporary.as_file().sync_all()?;
    temporary.persist(path).map_err(|error| error.error)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn canonical_links_and_tree_paths_share_document_identity() {
        let directory = tempfile::tempdir_in("tmp").unwrap();
        let path = directory.path().join("linked.md");
        fs::write(&path, "# Link").unwrap();
        let ordinary = Document::open(path.clone()).unwrap();
        let linked = Document::open(path.canonicalize().unwrap()).unwrap();
        assert_eq!(ordinary.path, linked.path);
    }

    #[test]
    fn opening_relative_file_keeps_an_absolute_document_root() {
        let file = NamedTempFile::new_in(".").unwrap();
        fs::write(file.path(), "# Relative document").unwrap();
        let document = Document::open(PathBuf::from(file.path().file_name().unwrap())).unwrap();
        assert!(document.path.as_ref().unwrap().is_absolute());
        assert_eq!(document.content, "# Relative document");
    }

    #[test]
    fn dirty_state_tracks_saved_content() {
        let mut document = Document::default();
        assert!(!document.is_dirty());
        document.content.push_str("hello");
        assert!(document.is_dirty());
    }

    #[test]
    fn unchanged_save_preserves_external_content_and_save_as_still_writes() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("original.md");
        let copy = directory.path().join("copy.md");
        fs::write(&path, "# Original").unwrap();
        let mut document = Document::open(path.clone()).unwrap();
        // An untouched editor must not overwrite a file changed by another program.
        fs::write(&path, "# External change").unwrap();
        assert_eq!(document.save().unwrap(), SaveOutcome::Unchanged);
        assert_eq!(fs::read_to_string(&path).unwrap(), "# External change");
        document.content.push_str(" edited");
        document.content = "# Original".into(); // Edit followed by undo is also unchanged.
        assert_eq!(document.save().unwrap(), SaveOutcome::Unchanged);
        assert_eq!(fs::read_to_string(&path).unwrap(), "# External change");
        document.save_as(copy.clone()).unwrap();
        assert_eq!(fs::read_to_string(&copy).unwrap(), "# Original");
        document.content = "# Modified".into();
        assert_eq!(document.save().unwrap(), SaveOutcome::Written);
        assert_eq!(fs::read_to_string(&copy).unwrap(), "# Modified");
        assert_eq!(document.save().unwrap(), SaveOutcome::Unchanged);
    }

    #[test]
    fn atomic_write_replaces_existing_file() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("note.md");
        fs::write(&path, "old").unwrap();
        atomic_write(&path, b"new").unwrap();
        assert_eq!(fs::read_to_string(path).unwrap(), "new");
    }
}
