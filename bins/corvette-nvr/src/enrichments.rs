//! Local model residency only. No model discovery, network clients or inference.
use memmap2::Mmap;
use std::{io, path::Path};

#[derive(Default)]
pub(super) struct Weights(Option<[Mmap; 2]>);

impl Weights {
    pub(super) fn apply(&mut self, base: &Path, enabled: bool) -> io::Result<()> {
        if self.0.is_some() != enabled {
            // Stage both before publication. An unchanged request never touches disk.
            self.0 = enabled.then(|| load_pair(base)).transpose()?;
        }
        Ok(())
    }

    #[cfg(unix)]
    fn report(&self) {
        let bytes: usize = self.0.iter().flatten().map(|weight| weight.len()).sum();
        tracing::info!("resident face weights: {bytes} bytes");
    }
}

#[cfg(unix)]
pub(super) struct Reload {
    path: std::path::PathBuf,
    core: corvette_config::CorvetteConfig,
    weights: Weights,
    hup: tokio::signal::unix::Signal,
}

#[cfg(unix)]
impl Reload {
    pub(super) fn install(
        path: &Path,
        core: corvette_config::CorvetteConfig,
        weights: Weights,
    ) -> io::Result<Self> {
        use tokio::signal::unix::{SignalKind, signal};
        let hup = signal(SignalKind::hangup())?;
        weights.report();
        Ok(Self {
            path: path.into(),
            core,
            weights,
            hup,
        })
    }

    pub(super) async fn watch(mut self) {
        // Serialize requests. Never block a camera worker on YAML or model I/O.
        while self.hup.recv().await.is_some() {
            let job = tokio::task::spawn_blocking(move || {
                match self.reload() {
                    Ok(()) => self.weights.report(),
                    Err(reason) => tracing::warn!("reload rejected: {reason}"),
                }
                self
            });
            let Ok(next) = job.await else {
                return;
            };
            self = next;
        }
    }

    fn reload(&mut self) -> Result<(), &'static str> {
        let (candidate, enabled) = super::serve_config(&self.path)?;
        if candidate != self.core {
            return Err("other configuration changes require restart");
        }
        self.weights
            .apply(super::config_dir(&self.path), enabled)
            .map_err(|_| "cannot load face weights")
    }
}

fn load_pair(base: &Path) -> io::Result<[Mmap; 2]> {
    #[cfg(not(unix))]
    {
        let _ = base;
        Err(io::ErrorKind::Unsupported.into())
    }
    #[cfg(unix)]
    {
        use rustix::fs::{Mode, OFlags, open, openat};
        // Anchor both names to one directory descriptor even across a rename.
        let flags = OFlags::RDONLY
            .union(OFlags::NOFOLLOW)
            .union(OFlags::CLOEXEC);
        let dir = open(
            base.join("models"),
            flags.union(OFlags::DIRECTORY),
            Mode::empty(),
        )?;
        let read = |name: &str| {
            let fd = openat(&dir, name, flags.union(OFlags::NONBLOCK), Mode::empty())?;
            read_weights(fd.into())
        };
        Ok([
            read("face-detector.safetensors")?,
            read("face-recognizer.safetensors")?,
        ])
    }
}

#[cfg(unix)]
fn read_weights(mut file: std::fs::File) -> io::Result<Mmap> {
    use io::{ErrorKind::InvalidData, Read};
    let info = file.metadata()?;
    let size = info.len();
    if !info.is_file() || !(8..=268_435_456).contains(&size) {
        return Err(InvalidData.into());
    }
    let mut header = [0; 8];
    file.read_exact(&mut header)?;
    if u64::from_le_bytes(header) > 1_048_576 {
        return Err(InvalidData.into());
    }
    // Private snapshot: source edits cannot invalidate the mapping, and dropping
    // it unmaps the payload instead of leaving large free blocks in malloc.
    let mut bytes = memmap2::MmapMut::map_anon(size as usize)?;
    bytes[..8].copy_from_slice(&header);
    file.read_exact(&mut bytes[8..])?;
    let (_, metadata) = safetensors::SafeTensors::read_metadata(&bytes).map_err(|_| InvalidData)?;
    if metadata.data_len() == 0 {
        return Err(InvalidData.into());
    }
    bytes.make_read_only()
}

#[cfg(all(test, unix))]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink};

    fn model(header_size: usize, value: u8) -> Vec<u8> {
        let mut file = (header_size as u64).to_le_bytes().to_vec();
        file.extend_from_slice(br#"{"w":{"dtype":"U8","shape":[1],"data_offsets":[0,1]}}"#);
        file.resize(header_size + 8, b' ');
        file.push(value);
        file
    }

    // @REQ-FND-004
    #[test]
    fn only_confined_complete_weights_become_resident() {
        let dir = tempfile::tempdir().expect("config");
        let base = dir.path();
        let models = base.join("models");
        let outside = base.join("outside");
        fs::create_dir(&outside).expect("models");
        let first = model(1_048_576, 12);
        let second = model(64, 45);
        let detector = "face-detector.safetensors";
        let recognizer = "face-recognizer.safetensors";
        fs::write(outside.join(detector), &first).expect("first");
        fs::write(outside.join(recognizer), &second).expect("second");
        symlink(&outside, &models).expect("link");
        let mut weights = Weights::default();
        weights.apply(base, false).expect("disabled");
        assert!(weights.0.is_none());
        assert!(weights.apply(base, true).is_err());
        fs::remove_file(&models).expect("unlink");
        fs::create_dir(&models).expect("models");
        fs::write(models.join(detector), &first).expect("detector");
        let path = models.join(recognizer);
        symlink(outside.join(recognizer), &path).expect("link");
        assert!(weights.apply(base, true).is_err());
        assert!(weights.0.is_none());
        fs::remove_file(&path).expect("unlink");
        fs::write(&path, &second).expect("recognizer");
        weights.apply(base, true).expect("enabled");
        let [a, b] = weights.0.as_ref().expect("pair");
        assert_eq!(&a[..], first);
        assert_eq!(&b[..], second);
        weights.apply(base, false).expect("release");
        assert!(weights.0.is_none());
    }

    // @REQ-FND-004
    #[test]
    fn reject_invalid_or_oversize_weights_before_use() {
        let dir = tempfile::tempdir().expect("config");
        let path = dir.path().join("weights");
        let reject = |path: &Path| {
            let file = fs::File::open(path).expect("open");
            assert_eq!(
                read_weights(file).expect_err("reject").kind(),
                io::ErrorKind::InvalidData
            );
        };
        reject(dir.path());
        let mut truncated = model(64, 1);
        truncated.pop();
        for data in [
            truncated,
            vec![],
            b"\x02\0\0\0\0\0\0\0{}".to_vec(),
            model(1_048_577, 2),
        ] {
            fs::write(&path, data).expect("write");
            reject(&path);
        }
        fs::File::create(&path)
            .expect("sparse")
            .set_len(268_435_457)
            .expect("limit");
        reject(&path);
    }
}
