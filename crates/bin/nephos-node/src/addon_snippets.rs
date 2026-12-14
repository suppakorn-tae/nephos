//! Stages cloud-init vendor snippets in the local Proxmox snippets storage.

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::path::{Component, Path, PathBuf};

use nephos_proto::{AddonSnippet, ConfigSection, DesiredHostConfig};
use rustix::fs::{Mode, OFlags, mkdirat, open, openat};
use rustix::io::Errno;
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::dataplane::{DataPlane, DataPlaneError, render};

const STORAGE: &str = "nephos-snippets";
const DIRECTORY: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

#[derive(Debug, Error)]
enum SnippetError {
    #[error("read Proxmox storage config {path}: {source}")]
    StorageConfig { path: PathBuf, source: io::Error },
    #[error("Proxmox storage nephos-snippets is absent")]
    StorageAbsent,
    #[error("Proxmox storage nephos-snippets does not enable snippets content")]
    NoSnippetsContent,
    #[error("Proxmox snippets path {path} is not writable: {source}")]
    NotWritable { path: PathBuf, source: io::Error },
    #[error("add-on snippet belongs to storage {0}, expected nephos-snippets")]
    WrongStorage(String),
    #[error("SHA-256 checksum does not match the snippet content")]
    Checksum,
    #[error(transparent)]
    Protocol(#[from] nephos_proto::ProtocolError),
}

pub(crate) struct AddonSnippetPlane<D> {
    inner: D,
    storage_config: PathBuf,
}

impl<D> AddonSnippetPlane<D> {
    pub(crate) fn new(inner: D, storage_config: impl Into<PathBuf>) -> Self {
        Self {
            inner,
            storage_config: storage_config.into(),
        }
    }
}

impl<D: DataPlane> DataPlane for AddonSnippetPlane<D> {
    fn current(
        &self,
        section: ConfigSection,
        config: &DesiredHostConfig,
    ) -> Result<Option<String>, DataPlaneError> {
        if section != ConfigSection::AddonSnippets {
            return self.inner.current(section, config);
        }

        // Storage errors make this section due for apply, where they can be
        // reported without skipping the other sections or the state report.
        if self.applied_addon_snippets(config).len() == config.addon_snippets.len() {
            return render(config, section).map(Some);
        }
        Ok(None)
    }

    fn apply(
        &self,
        section: ConfigSection,
        rendered: &str,
        config: &DesiredHostConfig,
    ) -> Result<(), DataPlaneError> {
        if section != ConfigSection::AddonSnippets {
            return self.inner.apply(section, rendered, config);
        }
        if config.addon_snippets.is_empty() {
            return Ok(());
        }
        let mut errors = Vec::new();
        let mut ready = Vec::new();
        for snippet in &config.addon_snippets {
            match verified_filename(snippet) {
                Ok(filename) => ready.push((snippet, filename)),
                Err(error) => errors.push(format!("{}: {error}", snippet.volid)),
            }
        }
        // Verify before touching the storage, including before creating the directory.
        if !ready.is_empty() {
            let dir = SnippetDirectory::open(&self.storage_config, true)
                .map_err(|error| DataPlaneError::AddonSnippets(error.to_string()))?;
            for (snippet, filename) in ready {
                if let Err(error) = dir.stage(snippet, filename) {
                    errors.push(format!("{}: {error}", snippet.volid));
                }
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(DataPlaneError::AddonSnippets(errors.join("; ")))
        }
    }

    fn applied_addon_snippets(&self, config: &DesiredHostConfig) -> Vec<String> {
        if config.addon_snippets.is_empty() {
            return Vec::new();
        }
        let Ok(dir) = SnippetDirectory::open(&self.storage_config, false) else {
            return Vec::new();
        };
        config
            .addon_snippets
            .iter()
            .filter_map(|snippet| {
                let filename = verified_filename(snippet).ok()?;
                dir.matches(snippet, filename)
                    .ok()?
                    .then(|| snippet.volid.clone())
            })
            .collect()
    }
}

struct SnippetDirectory {
    path: PathBuf,
    dir: File,
}

impl SnippetDirectory {
    fn open(storage_config: &Path, create: bool) -> Result<Self, SnippetError> {
        let config =
            fs::read_to_string(storage_config).map_err(|source| SnippetError::StorageConfig {
                path: storage_config.to_owned(),
                source,
            })?;
        let (root, subdir) = storage_paths(&config)?;
        let path = root.join(subdir);
        let writable_error = |source: Errno| SnippetError::NotWritable {
            path: path.clone(),
            source: source.into(),
        };
        let mut dir = open(root, DIRECTORY, Mode::empty()).map_err(writable_error)?;
        // Resolve each component against a pinned directory to keep nested
        // overrides beneath the storage root even if a path is swapped.
        for component in subdir.components() {
            let name = component.as_os_str();
            if create
                && let Err(error) = mkdirat(&dir, name, Mode::from_raw_mode(0o755))
                && error != Errno::EXIST
            {
                return Err(writable_error(error));
            }
            dir = openat(dir, name, DIRECTORY, Mode::empty()).map_err(writable_error)?;
        }
        Ok(Self {
            path,
            dir: File::from(dir),
        })
    }

    fn matches(&self, snippet: &AddonSnippet, filename: &str) -> io::Result<bool> {
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let file = match openat(&self.dir, filename, flags, Mode::empty()) {
            Ok(fd) => File::from(fd),
            Err(Errno::NOENT) => return Ok(false),
            Err(error) => return Err(error.into()),
        };
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(io::Error::other(
                "snippet destination must be a regular file",
            ));
        }
        let size = snippet.content.len() as u64;
        if metadata.len() != size {
            return Ok(false);
        }
        let mut content = Vec::with_capacity(snippet.content.len());
        file.take(size + 1).read_to_end(&mut content)?;
        Ok(hex::encode(Sha256::digest(&content)).eq_ignore_ascii_case(&snippet.checksum))
    }

    fn stage(&self, snippet: &AddonSnippet, filename: &str) -> Result<(), SnippetError> {
        self.write_if_changed(snippet, filename)
            .map_err(|source| SnippetError::NotWritable {
                path: self.path.join(filename),
                source,
            })
    }

    fn write_if_changed(&self, snippet: &AddonSnippet, filename: &str) -> io::Result<()> {
        if self.matches(snippet, filename)? {
            return Ok(());
        }
        // Pin the directory for both temp creation and rename so a swapped
        // path or symlink cannot redirect the write.
        let directory = PathBuf::from(format!("/proc/self/fd/{}", self.dir.as_raw_fd()));
        let mut temp = tempfile::NamedTempFile::new_in(&directory)?;
        temp.write_all(snippet.content.as_bytes())?;
        temp.as_file().sync_all()?;
        temp.persist(directory.join(filename))
            .map_err(|error| error.error)?;
        self.dir.sync_all()
    }
}

fn verified_filename(snippet: &AddonSnippet) -> Result<&str, SnippetError> {
    let (storage, filename) = AddonSnippet::volume_parts(&snippet.volid)?;
    if storage != STORAGE {
        return Err(SnippetError::WrongStorage(storage.to_owned()));
    }
    let digest = hex::encode(Sha256::digest(snippet.content.as_bytes()));
    if !digest.eq_ignore_ascii_case(&snippet.checksum) {
        return Err(SnippetError::Checksum);
    }
    Ok(filename)
}

fn storage_paths(config: &str) -> Result<(&Path, &Path), SnippetError> {
    let mut lines = config.lines().filter(|line| {
        let trimmed = line.trim();
        !trimmed.is_empty() && !trimmed.starts_with('#')
    });
    lines
        .by_ref()
        .find(|line| {
            !line.starts_with(char::is_whitespace)
                && line
                    .split_once(':')
                    .is_some_and(|(_, name)| name.trim() == STORAGE)
        })
        .ok_or(SnippetError::StorageAbsent)?;

    let mut path = None;
    let mut snippets = false;
    let mut subdir = Path::new("snippets");
    for line in lines.take_while(|line| line.starts_with(char::is_whitespace)) {
        if let Some((key, value)) = line.trim().split_once(char::is_whitespace) {
            match key {
                "path" => path = Some(Path::new(value.trim())),
                "content" => snippets = value.split(',').any(|ty| ty.trim() == "snippets"),
                "content-dirs" => {
                    if let Some((_, value)) = value.rsplit(',').find_map(|mapping| {
                        mapping
                            .split_once('=')
                            .filter(|(ty, _)| ty.trim() == "snippets")
                    }) {
                        subdir = Path::new(value.trim());
                    }
                }
                _ => {}
            }
        }
    }
    if !snippets {
        return Err(SnippetError::NoSnippetsContent);
    }
    let path = path
        .filter(|path| path.is_absolute())
        .ok_or_else(|| SnippetError::NotWritable {
            path: path.unwrap_or_else(|| Path::new("<unset>")).to_owned(),
            source: io::Error::other("storage must have an absolute path"),
        })?;
    if subdir.as_os_str().is_empty()
        || subdir
            .components()
            .any(|part| !matches!(part, Component::Normal(_) | Component::CurDir))
    {
        return Err(SnippetError::NotWritable {
            path: subdir.to_owned(),
            source: io::Error::other("snippets override must be relative to the storage root"),
        });
    }
    Ok((path, subdir))
}

#[cfg(test)]
mod tests;
