// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 NexQL-OSS Team

//! The bearer token the HTTP server uses when none is given.
//!
//! It is made once and kept in the data folder, so clients keep working after
//! a restart. A lock file keeps two servers that start together from making
//! two tokens, and a rename keeps anyone from seeing a half-written one.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

const FILE_NAME: &str = "http-token";
const LOCK_NAME: &str = "http-token.lock";
const TOKEN_BYTES: usize = 32;
/// Length of `TOKEN_BYTES` in base64 without padding.
const TOKEN_CHARS: usize = 43;

pub struct StoredToken {
    pub token: String,
    pub path: PathBuf,
    /// Why an existing file was replaced, to tell the user.
    pub replaced: Option<&'static str>,
}

/// `~/.local/share/nexql-mcp`. `None` without a home folder.
pub fn data_dir() -> Option<PathBuf> {
    data_dir_in(std::env::home_dir())
}

/// A relative home would put the secret wherever the server was started.
fn data_dir_in(home: Option<PathBuf>) -> Option<PathBuf> {
    home.filter(|h| h.is_absolute())
        .map(|h| h.join(".local").join("share").join("nexql-mcp"))
}

/// The token stored in `dir`, made first when there is no usable one.
pub fn load_or_create(dir: &Path) -> Result<StoredToken, String> {
    let path = dir.join(FILE_NAME);
    let failed = |e: io::Error| {
        format!(
            "cannot keep the HTTP token in {}: {e}. Fix that, or pass --http-token",
            path.display()
        )
    };
    create_dir(dir).map_err(failed)?;
    // Held until this function returns.
    let lock = private_options()
        .create(true)
        .truncate(false)
        .open(dir.join(LOCK_NAME))
        .map_err(failed)?;
    fs2::FileExt::lock_exclusive(&lock).map_err(failed)?;

    let replaced = match fs::symlink_metadata(&path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(failed(e)),
        Ok(meta) if !meta.is_file() => {
            return Err(format!(
                "{} is a link or not a regular file, so it is not used. Remove it, or pass --http-token",
                path.display()
            ));
        }
        Ok(meta) if open_to_others(&meta) => Some("other users could read or change it"),
        Ok(_) => match read_token(&path).map_err(failed)? {
            Some(token) => {
                return Ok(StoredToken {
                    token,
                    path,
                    replaced: None,
                });
            }
            None => Some("it did not hold a token"),
        },
    };

    let token = new_token()?;
    write_token(dir, &path, &token).map_err(failed)?;
    Ok(StoredToken {
        token,
        path,
        replaced,
    })
}

fn create_dir(dir: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)
}

/// Write options for a file only its owner can open, from the moment it exists.
fn private_options() -> OpenOptions {
    let mut options = OpenOptions::new();
    options.write(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options
}

#[cfg(unix)]
fn open_to_others(meta: &fs::Metadata) -> bool {
    std::os::unix::fs::PermissionsExt::mode(&meta.permissions()) & 0o066 != 0
}

#[cfg(not(unix))]
fn open_to_others(_meta: &fs::Metadata) -> bool {
    false
}

fn read_token(path: &Path) -> io::Result<Option<String>> {
    let mut bytes = Vec::new();
    File::open(path)?.take(1024).read_to_end(&mut bytes)?;
    // An editor may have added a newline.
    let token = bytes.trim_ascii_end();
    let well_formed = token.len() == TOKEN_CHARS
        && token
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'));
    Ok(well_formed.then(|| token.iter().map(|&b| char::from(b)).collect()))
}

fn new_token() -> Result<String, String> {
    let mut bytes = [0u8; TOKEN_BYTES];
    getrandom::fill(&mut bytes)
        .map_err(|e| format!("cannot make an HTTP token: {e}. Pass --http-token"))?;
    Ok(base64url(&bytes))
}

/// URL-safe base64 without padding (RFC 4648, section 5).
fn base64url(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity((bytes.len() * 4).div_ceil(3));
    for chunk in bytes.chunks(3) {
        let mut group = [0u8; 4];
        group[1..1 + chunk.len()].copy_from_slice(chunk);
        let group = u32::from_be_bytes(group);
        for i in 0..=chunk.len() {
            let index = (group >> (18 - 6 * i)) & 0x3f;
            out.push(char::from(ALPHABET[index as usize]));
        }
    }
    out
}

/// Put `token` at `path` in one step. The caller holds the lock.
fn write_token(dir: &Path, path: &Path, token: &str) -> io::Result<()> {
    let temp = dir.join(format!("{FILE_NAME}.{}.tmp", uuid::Uuid::new_v4()));
    let written = private_options()
        .create_new(true)
        .open(&temp)
        .and_then(|mut file| {
            file.write_all(token.as_bytes())?;
            file.sync_all()
        })
        .and_then(|()| fs::rename(&temp, path));
    if written.is_err() {
        let _ = fs::remove_file(&temp);
    }
    written
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entries(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn base64url_matches_rfc_4648() {
        for (bytes, want) in [
            (&b""[..], ""),
            (b"f", "Zg"),
            (b"fo", "Zm8"),
            (b"foo", "Zm9v"),
            (b"foobar", "Zm9vYmFy"),
            (&[0xfb, 0xff, 0xbf], "-_-_"),
        ] {
            assert_eq!(base64url(bytes), want);
        }
        assert_eq!(base64url(&[0; TOKEN_BYTES]).len(), TOKEN_CHARS);
    }

    #[test]
    fn no_data_folder_without_an_absolute_home() {
        assert_eq!(data_dir_in(None), None);
        assert_eq!(data_dir_in(Some(PathBuf::new())), None);
        assert_eq!(data_dir_in(Some("relative".into())), None);
    }

    #[test]
    fn creates_the_file_once_and_reuses_it() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join("data");
        let first = load_or_create(&dir).unwrap();
        assert_eq!(first.path, dir.join(FILE_NAME));
        assert_eq!(first.token.len(), TOKEN_CHARS);
        assert_eq!(fs::read_to_string(&first.path).unwrap(), first.token);
        assert!(first.replaced.is_none());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&first.path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let second = load_or_create(&dir).unwrap();
        assert_eq!(second.token, first.token);
        assert!(second.replaced.is_none());
        assert_eq!(entries(&dir), [FILE_NAME, LOCK_NAME]);
    }

    #[test]
    fn a_trailing_newline_is_accepted() {
        let dir = tempfile::tempdir().unwrap();
        let first = load_or_create(dir.path()).unwrap();
        fs::write(&first.path, format!("{}\n", first.token)).unwrap();
        assert_eq!(load_or_create(dir.path()).unwrap().token, first.token);
    }

    #[test]
    fn replaces_an_empty_or_malformed_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = load_or_create(dir.path()).unwrap().path;
        let long = "a".repeat(TOKEN_CHARS + 1);
        let spaced = format!("{} b", "a".repeat(TOKEN_CHARS - 2));
        for bad in ["", "\n", "short", &long, &spaced] {
            fs::write(&path, bad).unwrap();
            let stored = load_or_create(dir.path()).unwrap();
            assert!(stored.replaced.is_some(), "{bad:?}");
            assert_eq!(fs::read_to_string(&path).unwrap(), stored.token);
        }
    }

    #[cfg(unix)]
    #[test]
    fn replaces_a_file_other_users_can_read_or_write() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let mut old = load_or_create(dir.path()).unwrap();
        for mode in [0o640, 0o604, 0o620, 0o602] {
            fs::set_permissions(&old.path, fs::Permissions::from_mode(mode)).unwrap();
            let stored = load_or_create(dir.path()).unwrap();
            assert!(stored.replaced.is_some(), "{mode:o}");
            assert_ne!(stored.token, old.token, "{mode:o}");
            let now = fs::metadata(&stored.path).unwrap().permissions().mode();
            assert_eq!(now & 0o777, 0o600);
            old = stored;
        }
    }

    #[cfg(unix)]
    #[test]
    fn refuses_a_link() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("elsewhere");
        fs::write(&target, "a".repeat(TOKEN_CHARS)).unwrap();
        std::os::unix::fs::symlink(&target, dir.path().join(FILE_NAME)).unwrap();
        let err = load_or_create(dir.path()).err().unwrap();
        assert!(
            err.contains("link") && err.contains("--http-token"),
            "{err}"
        );
        assert_eq!(
            fs::read_to_string(&target).unwrap(),
            "a".repeat(TOKEN_CHARS)
        );
    }

    #[test]
    fn an_unusable_data_folder_names_the_flag() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("file");
        fs::write(&file, "").unwrap();
        let err = load_or_create(&file.join("data")).err().unwrap();
        assert!(err.contains("--http-token"), "{err}");
    }

    #[test]
    fn servers_starting_together_get_the_same_token() {
        for _ in 0..20 {
            let dir = tempfile::tempdir().unwrap();
            let barrier = std::sync::Barrier::new(8);
            let tokens: Vec<String> = std::thread::scope(|scope| {
                let handles: Vec<_> = (0..8)
                    .map(|_| {
                        scope.spawn(|| {
                            barrier.wait();
                            let stored = load_or_create(dir.path()).unwrap();
                            assert!(stored.replaced.is_none());
                            stored.token
                        })
                    })
                    .collect();
                handles.into_iter().map(|h| h.join().unwrap()).collect()
            });
            assert!(tokens.iter().all(|t| *t == tokens[0]));
            assert_eq!(entries(dir.path()), [FILE_NAME, LOCK_NAME]);
        }
    }
}
