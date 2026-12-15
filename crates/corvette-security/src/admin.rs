//! Local account credentials. Only a salted PHC verifier lives on disk.
use crate::SecretValue;
use argon2::{
    Algorithm, Argon2, Params, PasswordHasher, PasswordVerifier, Version,
    password_hash::{PasswordHashString, SaltString},
};
use corvette_domain::HardwareTier;
use std::{
    fs,
    io::{self, Read, Write},
    path::Path,
};

const FILE: &str = "admin.phc";
pub const ADMIN: &str = "admin";

/// Viewer filenames use the same path-safe slug alphabet as camera IDs.
#[derive(
    Clone,
    Debug,
    PartialOrd,
    Ord,
    PartialEq,
    Eq,
    serde::Serialize,
    serde::Deserialize,
    schemars::JsonSchema,
)]
#[serde(try_from = "String")]
pub struct ViewerName(String);

impl TryFrom<String> for ViewerName {
    type Error = &'static str;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        corvette_domain::CameraId::new(&value).map_err(|_| "invalid viewer name")?;
        if value == ADMIN {
            return Err("reserved viewer name");
        }
        Ok(Self(value))
    }
}

impl ViewerName {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

fn verifier_path(base: &Path, viewer: Option<&ViewerName>) -> std::path::PathBuf {
    match viewer {
        None => base.join(FILE),
        Some(viewer) => base.join(format!("viewer-{}.phc", viewer.as_str())),
    }
}
const ECO: (u32, u32) = (19_456, 2);
const STANDARD: (u32, u32) = (32_768, 3);

fn profile(tier: HardwareTier) -> (u32, u32) {
    match tier {
        HardwareTier::EcoLegacy => ECO,
        _ => STANDARD,
    }
}

/// No Debug, Display or serialization for password verifiers.
pub struct Verifier(PasswordHashString);

impl Verifier {
    /// Create once, allowing concurrent setup processes to race without overwriting.
    pub fn create(
        base: &Path,
        viewer: Option<&ViewerName>,
        password: &SecretValue,
        tier: HardwareTier,
    ) -> io::Result<()> {
        let text = password.expose_secret();
        if !(15..=256).contains(&text.chars().count()) || text.chars().any(char::is_control) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let path = verifier_path(base, viewer);
        if path.try_exists()? {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        let mut random = [0; 16];
        getrandom::fill(&mut random).map_err(|_| io::ErrorKind::Other)?;
        let salt = SaltString::encode_b64(&random).map_err(|_| io::ErrorKind::InvalidData)?;
        let (memory, passes) = profile(tier);
        let params =
            Params::new(memory, passes, 1, None).map_err(|_| io::ErrorKind::InvalidInput)?;
        let hash = Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
            .hash_password(text.as_bytes(), &salt)
            .map_err(|_| io::ErrorKind::InvalidData)?;
        let mut temp = tempfile::NamedTempFile::new_in(base)?;
        write!(temp, "{hash}")?;
        temp.as_file().sync_all()?;
        temp.persist_noclobber(path)?;
        #[cfg(unix)]
        fs::File::open(base)?.sync_all()?;
        Ok(())
    }

    /// Absence is unconfigured; malformed or linked files fail closed.
    pub fn load(base: &Path, viewer: Option<&ViewerName>) -> io::Result<Option<Self>> {
        let path = verifier_path(base, viewer);
        let meta = match path.symlink_metadata() {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            other => other?,
        };
        if !meta.is_file() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut raw = String::new();
        fs::File::open(path)?.take(512).read_to_string(&mut raw)?;
        Self::parse(&raw)
            .map(Some)
            .ok_or_else(|| io::ErrorKind::InvalidData.into())
    }

    fn parse(raw: &str) -> Option<Self> {
        let phc = PasswordHashString::new(raw).ok()?;
        let hash = phc.password_hash();
        let mut bytes = [0; 16];
        let salt = hash.salt?.decode_b64(&mut bytes).ok()?;
        if (
            hash.algorithm.as_str(),
            hash.version,
            salt.len(),
            hash.hash?.len(),
        ) != ("argon2id", Some(19), 16, 32)
        {
            return None;
        }
        // PasswordVerifier honors the stored parameters, so whitelist exact costs first.
        [ECO, STANDARD]
            .contains(&(hash.params.get_decimal("m")?, hash.params.get_decimal("t")?))
            .then_some(())?;
        if (hash.params.iter().count(), hash.params.get_decimal("p")?) != (3, 1) {
            return None;
        }
        Some(Self(phc))
    }

    pub fn accepts(&self, password: &SecretValue) -> bool {
        Argon2::default()
            .verify_password(password.expose_secret().as_bytes(), &self.0.password_hash())
            .is_ok()
    }
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;
    // @REQ-SEC-003
    #[test]
    fn constrained_profile_is_salted_and_costs_are_bounded_before_verification() {
        assert_eq!(profile(HardwareTier::Balanced), (32768, 3));
        assert_eq!(profile(HardwareTier::HighThroughput), (32768, 3));
        let dir = tempfile::tempdir().expect("directory");
        let base = dir.path();
        let create = |s: &str| {
            Verifier::create(
                base,
                None,
                &SecretValue::new(s).expect("password"),
                HardwareTier::EcoLegacy,
            )
        };
        for rejected in [
            "a".repeat(14),
            "b".repeat(257),
            "two lines\nnot allowed".into(),
        ] {
            assert_eq!(
                create(&rejected).expect_err("length").kind(),
                io::ErrorKind::InvalidInput
            );
        }
        let password = "a".repeat(15);
        let path = base.join(FILE);
        assert!(matches!(Verifier::load(base, None), Ok(None)));
        create(&password).expect("minimum");
        let encoded = fs::read_to_string(&path).expect("phc");
        assert!(encoded.starts_with("$argon2id$v=19$m=19456,t=2,p=1$"));
        for (old, new) in [
            ("argon2id", "argon2i"),
            ("19456", "65536"),
            ("t=2", "t=1"),
            ("p=1", "p=2"),
            ("v=19", "v=16"),
        ] {
            assert!(Verifier::parse(&encoded.replace(old, new)).is_none());
        }
        assert!(
            Verifier::load(base, None)
                .expect("load")
                .expect("admin")
                .accepts(&SecretValue::new(&password).expect("secret"))
        );
        fs::remove_file(&path).expect("clear");
        create(&password).expect("recreate");
        assert_ne!(fs::read_to_string(&path).expect("new salt"), encoded);
        assert!(
            Verifier::load(&path, None).is_err(),
            "non-directory errors are not fresh setups"
        );
        fs::remove_file(&path).expect("clear");
        create(&"é".repeat(256)).expect("maximum");
        fs::remove_file(&path).expect("clear");
        #[cfg(unix)]
        {
            let outside = tempfile::NamedTempFile::new().expect("outside");
            fs::write(outside.path(), encoded).expect("valid verifier");
            std::os::unix::fs::symlink(outside.path(), &path).expect("hash symlink");
            assert!(Verifier::load(base, None).is_err());
            fs::remove_file(&path).expect("unlink");
        }
        fs::create_dir(path).expect("not a regular file");
        assert!(Verifier::load(base, None).is_err());
    }
}
