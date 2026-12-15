//! Static, server-owned grants. Configuration and verifier changes take effect on restart.
use crate::Catalog;
use corvette_config::HttpsConfig;
use corvette_security::admin::{ADMIN, Verifier};
use std::{collections::HashMap, io, path::Path, sync::Arc};

pub(crate) const READ: u8 = 0b01;
pub(crate) const MANAGE: u8 = 0b10;

#[derive(Clone, Copy, serde::Serialize)]
#[serde(rename_all = "lowercase")]
#[repr(u8)]
pub(crate) enum Role {
    Viewer = READ,
    Admin = 0b11, // READ and MANAGE; future permission bits remain opt-in.
}

impl Role {
    pub fn permits(self, required: u8) -> bool {
        (self as u8 & required) == required
    }
}

pub(crate) struct Account {
    pub verifier: Verifier,
    pub favorites: crate::favorites::Favorites,
    pub role: Role,
    pub view: Arc<Catalog>,
}

pub(crate) type Accounts = HashMap<String, Arc<Account>>;

pub(crate) fn load(
    base: &Path,
    config: &HttpsConfig,
    catalog: Arc<Catalog>,
) -> io::Result<Accounts> {
    let mut accounts = Accounts::new();
    let Some(verifier) = Verifier::load(base, None)? else {
        return Ok(accounts);
    };
    for (name, grants) in &config.viewers {
        let verifier = Verifier::load(base, Some(name))?.ok_or(io::ErrorKind::NotFound)?;
        accounts.insert(
            name.as_str().to_owned(),
            Arc::new(Account {
                favorites: Default::default(),
                verifier,
                role: Role::Viewer,
                view: Arc::new(catalog.restrict(grants)),
            }),
        );
    }
    accounts.insert(
        ADMIN.into(),
        Arc::new(Account {
            favorites: Default::default(),
            verifier,
            role: Role::Admin,
            view: catalog,
        }),
    );
    Ok(accounts)
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;
    use corvette_config::CorvetteConfig;
    use corvette_domain::HardwareTier;
    use corvette_security::SecretValue;

    // @REQ-SEC-006
    #[test]
    fn roles_grant_only_the_declared_permissions() {
        assert!(Role::Viewer.permits(READ));
        assert!(!Role::Viewer.permits(MANAGE));
        assert!(!Role::Viewer.permits(READ | MANAGE));
        assert!(Role::Admin.permits(READ));
        assert!(Role::Admin.permits(MANAGE));
        assert!(Role::Admin.permits(READ | MANAGE));
        for role in [Role::Admin, Role::Viewer] {
            assert!(!role.permits(0b100));
        }
    }

    // @REQ-SEC-003 @REQ-SEC-006
    #[test]
    fn only_explicitly_configured_viewers_are_loaded_after_admin_bootstrap() {
        let dir = tempfile::tempdir().expect("root");
        let base = dir.path();
        let mut config = CorvetteConfig::from_yaml_str(
            "https: {port: 8971, certificate: c, private_key: k, viewers: {guest: []}}",
        )
        .expect("config")
        .https
        .expect("https");
        let viewer = config.viewers.keys().next().expect("name");
        let password = SecretValue::new("test fixture password").expect("secret");
        Verifier::create(base, Some(viewer), &password, HardwareTier::EcoLegacy).expect("guest");
        assert!(
            load(base, &config, Arc::default())
                .expect("locked")
                .is_empty()
        );
        Verifier::create(base, None, &password, HardwareTier::EcoLegacy).expect("admin");
        assert_eq!(load(base, &config, Arc::default()).expect("both").len(), 2);
        let grants = std::mem::take(&mut config.viewers);
        let accounts = load(base, &config, Arc::default()).expect("admin only");
        assert_eq!(accounts.len(), 1);
        assert!(accounts.contains_key(ADMIN));
        config.viewers = grants;
        let file = base.join("viewer-guest.phc");
        std::fs::remove_file(&file).expect("remove");
        assert!(load(base, &config, Arc::default()).is_err());
        std::fs::write(&file, "broken").expect("corrupt");
        assert!(load(base, &config, Arc::default()).is_err());
    }
}
