//! Revalidate the attachment index with authorization already available on this device.

use std::path::Path;

use super::{crypto, keys};

pub const DATABASE: &str = "message/message_resource.db";

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RecoveryReject {
    #[cfg_attr(unix, allow(dead_code))]
    UnsupportedPlatform,
    AuthorizationMissing,
    AuthorizationUnreadable,
    AuthorizationPermission,
    AuthorizationOwner,
    AuthorizationTooLarge,
    AuthorizationInvalid,
    AuthorizationMismatch,
    PageAuthFailed,
}

impl RecoveryReject {
    /// These failures stay paused until a new authorization can open the database.
    pub(crate) fn needs_authorization(self) -> bool {
        matches!(
            self,
            Self::AuthorizationMissing
                | Self::AuthorizationPermission
                | Self::AuthorizationOwner
                | Self::AuthorizationTooLarge
                | Self::AuthorizationInvalid
                | Self::AuthorizationMismatch
                | Self::PageAuthFailed
                | Self::UnsupportedPlatform
        )
    }
}

#[cfg(unix)]
fn read_private_passphrase(path: &Path) -> Result<Vec<u8>, RecoveryReject> {
    use std::fs::OpenOptions;
    use std::io::{ErrorKind, Read};
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|error| match error.kind() {
            ErrorKind::NotFound => RecoveryReject::AuthorizationMissing,
            ErrorKind::PermissionDenied => RecoveryReject::AuthorizationPermission,
            _ => RecoveryReject::AuthorizationUnreadable,
        })?;
    let metadata = file
        .metadata()
        .map_err(|_| RecoveryReject::AuthorizationUnreadable)?;
    if !metadata.is_file() {
        return Err(RecoveryReject::AuthorizationInvalid);
    }
    if metadata.mode() & 0o077 != 0 {
        return Err(RecoveryReject::AuthorizationPermission);
    }
    if metadata.uid() != unsafe { libc::geteuid() } {
        return Err(RecoveryReject::AuthorizationOwner);
    }

    const MAX_BYTES: u64 = 4096;
    let mut text = String::new();
    file.take(MAX_BYTES + 1)
        .read_to_string(&mut text)
        .map_err(|_| RecoveryReject::AuthorizationUnreadable)?;
    if text.len() as u64 > MAX_BYTES {
        return Err(RecoveryReject::AuthorizationTooLarge);
    }
    let source: serde_json::Value =
        serde_json::from_str(&text).map_err(|_| RecoveryReject::AuthorizationInvalid)?;
    keys::passphrase_from_text(
        source
            .get("passphrase")
            .and_then(|value| value.as_str())
            .ok_or(RecoveryReject::AuthorizationInvalid)?,
    )
    .ok_or(RecoveryReject::AuthorizationInvalid)
}

#[cfg(not(unix))]
fn read_private_passphrase(_path: &Path) -> Result<Vec<u8>, RecoveryReject> {
    Err(RecoveryReject::UnsupportedPlatform)
}

pub(super) fn revalidate(
    page: &[u8],
    previous_key: &[u8; crypto::KEY_LEN],
    previous_salt: &[u8],
    passphrase_file: &Path,
) -> Result<[u8; crypto::KEY_LEN], RecoveryReject> {
    let passphrase = read_private_passphrase(passphrase_file)?;
    // The saved file is shared across accounts. Prove it matches this account's old key.
    let derived = crypto::derive_enc_key(&passphrase, previous_salt)
        .map_err(|_| RecoveryReject::AuthorizationMismatch)?;
    if derived != *previous_key {
        return Err(RecoveryReject::AuthorizationMismatch);
    }
    crypto::verify_passphrase(page, &passphrase).ok_or(RecoveryReject::PageAuthFailed)
}

#[cfg(all(test, unix))]
mod tests {
    use std::fs;
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;

    use super::super::decrypt::{decrypt_account, decrypt_account_with_recovery, ReadFailure};
    use super::super::discover::{Account, DbFile};
    use super::keys::KeyStore;
    use super::*;
    use crate::task_runtime::verify_wechat_backup_read;

    #[test]
    fn resource_index_recovers_from_salt_change_with_previous_authorization() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("message_resource.db");
        let passphrase = [0x42; crypto::KEY_LEN];
        let old_salt = [0x11; crypto::SALT_LEN];
        let current_salt = [0x22; crypto::SALT_LEN];
        let old_key = crypto::derive_enc_key(&passphrase, &old_salt).unwrap();
        let current_key = crypto::derive_enc_key(&passphrase, &current_salt).unwrap();
        let fixture = |key: &[u8], salt: &[u8]| crypto::authenticated_fixture_page(key, salt, 1);
        let database = |path: &Path, rel: &str, encrypted| DbFile {
            rel: rel.into(),
            path: path.to_string_lossy().into(),
            size: crypto::PAGE_SIZE as u64,
            encrypted,
            salt: None,
            has_wal: false,
        };
        let mut dbs = vec![database(&source, DATABASE, true)];
        for (filename, rel) in [
            ("session.db", "session/session.db"),
            ("message_0.db", "message/message_0.db"),
        ] {
            let path = temp.path().join(filename);
            let fixture = rusqlite::Connection::open(&path).unwrap();
            fixture
                .execute_batch("CREATE TABLE fixture (value TEXT);")
                .unwrap();
            dbs.push(database(&path, rel, false));
        }
        let account = Account {
            id: "acct".into(),
            dir: temp.path().to_string_lossy().into(),
            db_count: dbs.len(),
            encrypted_count: 1,
            total_bytes: 0,
            modified_at: None,
            dbs,
        };
        let mut store = KeyStore::default();
        let rel = DATABASE;
        keys::store_key(&mut store, &account.id, rel, &old_key, &old_salt, "fixture");
        let key_store = keys::store_path(temp.path());
        keys::save(&key_store, &store).unwrap();
        let passphrase_file = temp.path().join("previously-authorized.json");
        let text = serde_json::json!({"passphrase": hex::encode(passphrase)});
        let mut file = tempfile::NamedTempFile::new_in(temp.path()).unwrap();
        write!(file, "{text}").unwrap();
        file.persist(&passphrase_file).unwrap();

        fs::write(&source, fixture(&old_key, &old_salt)).unwrap();
        assert_eq!(
            decrypt_account(temp.path(), &account, &store, true, true)[0].status,
            "ok"
        );
        // WeChat can publish a different file at the same database path.
        let mut replacement = tempfile::NamedTempFile::new_in(temp.path()).unwrap();
        replacement
            .write_all(&fixture(&current_key, &current_salt))
            .unwrap();
        replacement.persist(&source).unwrap();

        let outcomes = decrypt_account(temp.path(), &account, &store, true, true);
        assert_eq!(outcomes[0].status, "no-key");
        assert_eq!(
            outcomes[0].failure,
            Some(ReadFailure::PageOneAuth {
                salt_changed: Some(true),
                recovery: None,
            })
        );
        let missing = decrypt_account_with_recovery(
            temp.path(),
            &account,
            &store,
            true,
            true,
            Some(&temp.path().join("missing-passphrase.json")),
        );
        assert_eq!(
            missing[0].failure,
            Some(ReadFailure::PageOneAuth {
                salt_changed: Some(true),
                recovery: Some(RecoveryReject::AuthorizationMissing),
            })
        );
        assert!(verify_wechat_backup_read(&account.id, Some(rel), &outcomes, None).is_err());

        // Keep the database readable while denying writes to the key store.
        let key_dir = key_store.parent().unwrap();
        let original_permissions = fs::metadata(key_dir).unwrap().permissions();
        fs::set_permissions(key_dir, fs::Permissions::from_mode(0o500)).unwrap();
        let blocked = decrypt_account_with_recovery(
            temp.path(),
            &account,
            &store,
            true,
            true,
            Some(&passphrase_file),
        );
        fs::set_permissions(key_dir, original_permissions).unwrap();
        assert_eq!(blocked[0].status, "failed");
        assert_eq!(blocked[0].failure, Some(ReadFailure::RecoveryKeyWrite));
        assert!(matches!(
            verify_wechat_backup_read(&account.id, Some(rel), &blocked, None),
            Err(crate::task_runtime::WechatBackupReadError::Read(_))
        ));
        assert_eq!(
            keys::lookup(&keys::load(&key_store), &account.id, rel),
            keys::lookup(&store, &account.id, rel)
        );

        let outcomes = decrypt_account_with_recovery(
            temp.path(),
            &account,
            &store,
            true,
            true,
            Some(&passphrase_file),
        );
        assert_eq!(outcomes[0].status, "ok");
        assert!(verify_wechat_backup_read(&account.id, Some(rel), &outcomes, None).is_ok());

        let saved = keys::load(&key_store);
        assert_eq!(
            keys::lookup(&saved, &account.id, rel).unwrap().salt,
            hex::encode(current_salt)
        );
        assert_eq!(
            decrypt_account(temp.path(), &account, &saved, true, true)[0].status,
            "cached"
        );

        // A different account passphrase may produce a readable file, but it cannot
        // replace an existing credential without matching the previous authorization.
        let unrelated_passphrase = [0x67; crypto::KEY_LEN];
        let third_salt = [0x33; crypto::SALT_LEN];
        let unrelated_key = crypto::derive_enc_key(&unrelated_passphrase, &third_salt).unwrap();
        fs::write(&source, fixture(&unrelated_key, &third_salt)).unwrap();
        for passphrase in [passphrase, unrelated_passphrase] {
            let text = serde_json::json!({"passphrase": hex::encode(passphrase)});
            fs::write(&passphrase_file, text.to_string()).unwrap();
            let outcomes = decrypt_account_with_recovery(
                temp.path(),
                &account,
                &saved,
                true,
                true,
                Some(&passphrase_file),
            );
            assert_eq!(outcomes[0].status, "no-key");
            assert!(matches!(
                outcomes[0].failure,
                Some(ReadFailure::PageOneAuth {
                    salt_changed: Some(true),
                    recovery: Some(
                        RecoveryReject::AuthorizationMismatch | RecoveryReject::PageAuthFailed
                    ),
                })
            ));
            assert_eq!(
                keys::lookup(&keys::load(&key_store), &account.id, rel),
                keys::lookup(&saved, &account.id, rel),
            );
        }
    }
}
