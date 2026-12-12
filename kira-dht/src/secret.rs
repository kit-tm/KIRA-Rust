//! Obtaining the token [Secret] of this node: from a file, or at random.
//!
//! With a persistent secret ([load_or_create]) the owner keeps its entries across
//! restarts. A random secret ([random]) is the fallback: entries stored before a restart
//! can't be changed until they expire.

use std::{
    fs,
    io::{
        self,
        Read as _,
        Write as _,
    },
    os::unix::fs::OpenOptionsExt as _,
    path::Path,
};

use kira_dht_core::Secret;

/// A random secret.
pub fn random() -> Secret {
    Secret::from(rand::random::<[u8; _]>())
}

/// Reads the secret from `path`, or creates the file with a random secret.
///
/// A new file is only readable by its owner.
pub fn load_or_create(path: &Path) -> io::Result<Secret> {
    match fs::File::open(path) {
        Ok(mut file) => {
            let mut secret = [0; _];
            file.read_exact(&mut secret).map_err(|e| {
                io::Error::new(
                    e.kind(),
                    format!(
                        "{} must hold a {} byte secret: {e}",
                        path.display(),
                        Secret::SIZE
                    ),
                )
            })?;
            Ok(Secret::from(secret))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let secret: [u8; _] = rand::random();
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(path)?;
            file.write_all(&secret)?;
            file.sync_all()?;
            Ok(Secret::from(secret))
        }
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use kira_dht_core::api::KeyId;

    use super::*;

    #[test]
    fn random_secrets_differ() {
        let key = KeyId::from(1);
        assert_ne!(random().token(&key), random().token(&key));
    }

    #[test]
    fn secret_file_survives_restarts() {
        let path = std::env::temp_dir().join(format!("kira-dht-secret-{}", std::process::id()));
        let _ = fs::remove_file(&path);

        let created = load_or_create(&path).unwrap();
        let loaded = load_or_create(&path).unwrap();
        assert_eq!(created, loaded);
        let mode = fs::metadata(&path).unwrap().permissions();
        assert_eq!(
            std::os::unix::fs::PermissionsExt::mode(&mode) & 0o777,
            0o600
        );

        fs::write(&path, b"short").unwrap();
        assert!(load_or_create(&path).is_err());
        fs::remove_file(&path).unwrap();
    }
}
