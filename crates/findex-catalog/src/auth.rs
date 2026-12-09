//! Users' credentials, API Tokens and one-time Enrollment codes. Hashing happens in the caller;
//! the Catalog only stores and compares hashes.

use rusqlite::{OptionalExtension as _, params};

use crate::{Catalog, CatalogError, DeviceId};

/// Outcome of redeeming an Enrollment code.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum EnrollOutcome {
    /// The Device was registered.
    Enrolled(DeviceId),
    /// Unknown, used or expired code.
    Refused,
}

impl Catalog {
    /// Sets (or replaces) a User's password hash (a PHC string), creating the User if needed.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn set_password(&self, user: &str, phc: &str) -> Result<i64, CatalogError> {
        let id = self.ensure_user(user)?;
        self.conn.execute(
            "UPDATE users SET password_hash = ?2 WHERE id = ?1",
            params![id, phc],
        )?;
        Ok(id)
    }

    /// `(user id, password hash)` of a User, if it exists and has a password.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn password_of(&self, user: &str) -> Result<Option<(i64, String)>, CatalogError> {
        Ok(self
            .conn
            .query_row(
                "SELECT id, password_hash FROM users WHERE name = ?1 AND password_hash IS NOT NULL",
                [user],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?)
    }

    /// The id of the User called `user`, if it exists.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn user_id(&self, user: &str) -> Result<Option<i64>, CatalogError> {
        Ok(self
            .conn
            .query_row("SELECT id FROM users WHERE name = ?1", [user], |r| r.get(0))
            .optional()?)
    }

    /// The name of the User `user_id`, if it exists.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn user_name(&self, user_id: i64) -> Result<Option<String>, CatalogError> {
        Ok(self
            .conn
            .query_row("SELECT name FROM users WHERE id = ?1", [user_id], |r| {
                r.get(0)
            })
            .optional()?)
    }

    /// Whether the User holds the admin role (D9): only admins manage Server-wide settings such
    /// as Modules. Unknown Users aren't admins.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn is_admin(&self, user_id: i64) -> Result<bool, CatalogError> {
        Ok(self
            .conn
            .query_row("SELECT is_admin FROM users WHERE id = ?1", [user_id], |r| {
                r.get(0)
            })
            .optional()?
            .unwrap_or(false))
    }

    /// Grants or revokes the admin role. Refuses to revoke the last admin.
    ///
    /// # Errors
    /// SQLite errors; [`CatalogError::LastAdmin`] when it would leave no admin.
    pub fn set_admin(&mut self, user_id: i64, admin: bool) -> Result<(), CatalogError> {
        let tx = self.conn.transaction()?;
        tx.execute(
            "UPDATE users SET is_admin = ?2 WHERE id = ?1",
            params![user_id, admin],
        )?;
        let admins: i64 =
            tx.query_row("SELECT COUNT(*) FROM users WHERE is_admin = 1", [], |r| {
                r.get(0)
            })?;
        if admins == 0 {
            return Err(CatalogError::LastAdmin);
        }
        tx.commit()?;
        Ok(())
    }

    /// Stores an API Token hash for a User.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn add_api_token(
        &self,
        user_id: i64,
        name: &str,
        token_hash: &[u8],
        now_ns: i64,
    ) -> Result<(), CatalogError> {
        self.conn.execute(
            "INSERT INTO api_tokens(token_hash, user_id, name, created_ns) VALUES (?1, ?2, ?3, ?4)",
            params![token_hash, user_id, name, now_ns],
        )?;
        Ok(())
    }

    /// The User owning an API Token hash.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn user_by_token(&self, token_hash: &[u8]) -> Result<Option<i64>, CatalogError> {
        Ok(self
            .conn
            .query_row(
                "SELECT user_id FROM api_tokens WHERE token_hash = ?1",
                [token_hash],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Creates a one-time Enrollment code (stored as its hash) for a new Device of `user_id`.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn add_enrollment(
        &self,
        user_id: i64,
        device_name: &str,
        secret_hash: &[u8],
        expires_ns: i64,
    ) -> Result<(), CatalogError> {
        self.conn.execute(
            "INSERT INTO enrollments(secret_hash, user_id, device_name, expires_ns) VALUES (?1, ?2, ?3, ?4)",
            params![secret_hash, user_id, device_name, expires_ns],
        )?;
        Ok(())
    }

    /// Redeems an Enrollment code: registers `public_key` as a Device of the code's User. The code
    /// works once and only before it expires; both checks and the registration are one
    /// transaction.
    ///
    /// # Errors
    /// SQLite errors (e.g. the key is already registered).
    pub fn redeem_enrollment(
        &mut self,
        secret_hash: &[u8],
        public_key: &[u8],
        now_ns: i64,
    ) -> Result<EnrollOutcome, CatalogError> {
        let tx = self.conn.transaction()?;
        let found: Option<(i64, String)> = tx
            .query_row(
                "SELECT user_id, device_name FROM enrollments
                 WHERE secret_hash = ?1 AND used = 0 AND expires_ns > ?2",
                params![secret_hash, now_ns],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((user_id, name)) = found else {
            return Ok(EnrollOutcome::Refused);
        };
        tx.execute(
            "UPDATE enrollments SET used = 1 WHERE secret_hash = ?1",
            [secret_hash],
        )?;
        tx.execute(
            "INSERT INTO devices(owner_id, name, public_key, created_ns) VALUES (?1, ?2, ?3, ?4)",
            params![user_id, name, public_key, now_ns],
        )?;
        let id = DeviceId(tx.last_insert_rowid());
        tx.commit()?;
        Ok(EnrollOutcome::Enrolled(id))
    }

    /// A User preference (JSON text), if set.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn user_pref(&self, user_id: i64, key: &str) -> Result<Option<String>, CatalogError> {
        Ok(self
            .conn
            .query_row(
                "SELECT value FROM user_prefs WHERE user_id = ?1 AND key = ?2",
                params![user_id, key],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Stores a User preference, replacing the old value.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn set_user_pref(&self, user_id: i64, key: &str, value: &str) -> Result<(), CatalogError> {
        self.conn.execute(
            "INSERT INTO user_prefs (user_id, key, value) VALUES (?1, ?2, ?3)
             ON CONFLICT (user_id, key) DO UPDATE SET value = excluded.value",
            params![user_id, key, value],
        )?;
        Ok(())
    }
}
