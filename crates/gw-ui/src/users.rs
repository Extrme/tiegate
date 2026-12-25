//! The users file: name, password hash and role. It is written by the command
//! line only.

use std::fmt;
use std::io::ErrorKind;
use std::path::Path;

use argon2::Argon2;
use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use gw_core::exchange;
use serde::{Deserialize, Serialize};

use crate::random;

/// The fewest and the most characters of a password.
pub const SHORTEST: usize = 12;
const LONGEST: usize = 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// Sees the configuration.
    Viewer,
    /// Also changes, applies and rolls back.
    Editor,
}

impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Role::Viewer => "viewer",
            Role::Editor => "editor",
        })
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct User {
    pub name: String,
    /// The Argon2 hash, with its salt and parameters.
    pub password: String,
    pub role: Role,
}

// A hash is not for a log.
impl fmt::Debug for User {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("User")
            .field("name", &self.name)
            .field("role", &self.role)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Users {
    #[serde(default, rename = "user")]
    pub users: Vec<User>,
}

/// Whether a name can be a user's: it goes into the log.
pub fn is_name(name: &str) -> bool {
    let plain = |c: char| c.is_ascii_alphanumeric() || "._-@".contains(c);
    (1..=64).contains(&name.len()) && name.chars().all(plain)
}

/// The hash to keep of `password`.
pub fn hash(password: &str) -> Result<String, String> {
    let length = password.chars().count();
    if length < SHORTEST {
        return Err(format!("a password has at least {SHORTEST} characters"));
    }
    if password.len() > LONGEST {
        return Err(format!("a password has at most {LONGEST} bytes"));
    }
    let salt = SaltString::encode_b64(&random::bytes::<16>()).map_err(|e| e.to_string())?;
    let hash = Argon2::default().hash_password(password.as_bytes(), &salt);
    Ok(hash.map_err(|error| error.to_string())?.to_string())
}

/// Whether `password` is the one `hash` was made of. It takes a while, on
/// purpose.
pub fn verify(hash: &str, password: &str) -> bool {
    password.len() <= LONGEST
        && PasswordHash::new(hash).is_ok_and(|hash| {
            Argon2::default()
                .verify_password(password.as_bytes(), &hash)
                .is_ok()
        })
}

impl Users {
    /// The users of the file at `path`; none if there is no such file.
    pub fn load(path: &Path) -> Result<Self, String> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(format!("{}: {error}", path.display())),
        };
        // The message of the parser would quote the line, with its hash.
        toml::from_str(&text).map_err(|_| format!("{}: cannot be read", path.display()))
    }

    /// Replaces the file at `path` as a whole, readable by its group.
    pub fn save(&self, path: &Path) -> Result<(), String> {
        let text = toml::to_string(self).map_err(|error| error.to_string())?;
        exchange::replace(path, text.as_bytes(), 0o640)
            .map_err(|error| format!("{}: {error}", path.display()))
    }

    pub fn find(&self, name: &str) -> Option<&User> {
        self.users.iter().find(|user| user.name == name)
    }

    pub fn add(&mut self, name: &str, password: &str, role: Role) -> Result<(), String> {
        if !is_name(name) {
            return Err("a name has 1 to 64 letters, digits, `.`, `_`, `-` or `@`".to_owned());
        }
        if self.find(name).is_some() {
            return Err(format!("there is a user {name} already"));
        }
        self.users.push(User {
            name: name.to_owned(),
            password: hash(password)?,
            role,
        });
        Ok(())
    }

    pub fn set_password(&mut self, name: &str, password: &str) -> Result<(), String> {
        let user = self.users.iter_mut().find(|user| user.name == name);
        let user = user.ok_or_else(|| format!("there is no user {name}"))?;
        user.password = hash(password)?;
        Ok(())
    }

    pub fn remove(&mut self, name: &str) -> Result<(), String> {
        let before = self.users.len();
        self.users.retain(|user| user.name != name);
        if self.users.len() == before {
            return Err(format!("there is no user {name}"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{Role, Users, hash, is_name, verify};

    #[test]
    fn a_password_is_known_by_its_hash_only() {
        let kept = hash("correct horse battery").unwrap();
        assert!(kept.starts_with("$argon2id$"), "{kept}");
        assert!(!kept.contains("horse"));
        assert!(verify(&kept, "correct horse battery"));
        assert!(!verify(&kept, "correct horse batterx"));
        assert!(!verify("nonsense", "correct horse battery"));
        assert_ne!(kept, hash("correct horse battery").unwrap(), "salted");
        assert!(hash("too short").is_err());
    }

    #[test]
    fn the_file_holds_what_was_added() {
        let folder = std::env::temp_dir().join(format!("tiegate-users-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let path = folder.join("users.toml");
        let mut users = Users::load(&path).unwrap();
        assert!(users.users.is_empty());
        users.add("anna", "a long password", Role::Editor).unwrap();
        assert!(users.add("anna", "a long password", Role::Viewer).is_err());
        assert!(users.add("a b", "a long password", Role::Viewer).is_err());
        users.save(&path).unwrap();
        let read = Users::load(&path).unwrap();
        assert_eq!(read.find("anna").unwrap().role, Role::Editor);
        assert!(!format!("{read:?}").contains("argon2"));
        std::fs::write(&path, "[[user]]\nname = 1\npassword = \"$argon2id$x\"").unwrap();
        assert!(!Users::load(&path).unwrap_err().contains("argon2"));
        std::fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn names_stay_on_their_line() {
        assert!(is_name("anna.b@example"));
        for not in ["", "a b", "a\nb", "<x>"] {
            assert!(!is_name(not), "{not:?}");
        }
    }
}
