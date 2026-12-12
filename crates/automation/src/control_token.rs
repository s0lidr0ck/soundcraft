//! The token of a `soundcraft --control` channel (#877).
//!
//! Each run of the desktop app with `--control <port>` makes a fresh token and keeps it in a file
//! only the user can read ([`issue`]): `control-<port>.token` in the settings folder, or
//! `soundcraft-control-<port>.token` in the temp folder for a run without one. A client signs in
//! with it before its first request; [`find`] is how `soundcraft-cli app` and `mcp --connect`
//! read it. A program that can't read the user's files (a web page, another user) can't sign in.

use std::path::{Path, PathBuf};

use craft_automation::security;
use soundcraft_engine::file_access;

/// Names a token file other than the default ones ([`find`]).
pub const TOKEN_FILE_VAR: &str = "SOUNDCRAFT_CONTROL_TOKEN_FILE";

/// Where the channel on `port` keeps its token: in the settings folder `settings`, or in the temp
/// folder when there is none.
pub fn token_file(settings: Option<&Path>, port: u16) -> PathBuf {
    match settings {
        Some(dir) => dir.join(format!("control-{port}.token")),
        None => std::env::temp_dir().join(format!("soundcraft-control-{port}.token")),
    }
}

/// A fresh token for the channel on `port`, in a new file only the user can read
/// ([`token_file`]); a file an earlier run left there is replaced. Returns the file and the token.
pub fn issue(settings: Option<&Path>, port: u16) -> Result<(PathBuf, String), String> {
    let path = token_file(settings, port);
    // The app's own file, whatever folders a request is confined to.
    file_access::unconfined(|| {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("{}: cannot replace the old control token: {e}", path.display())),
        }
        // Creates the file owner-only (0600 on Unix, the user and SYSTEM on Windows).
        let token = security::server_token(None, Some(&path)).map_err(|e| e.to_string())?;
        Ok((path, token))
    })
}

/// The token of the channel on `port`, for a client: from the file `$SOUNDCRAFT_CONTROL_TOKEN_FILE`
/// names, else the newer of the settings folder's and the temp folder's ([`token_file`]), so a
/// file an earlier run left behind doesn't hide the current run's. The file must be the user's own
/// (the same checks the app made creating it).
pub fn find(settings: Option<&Path>, port: u16) -> Result<String, String> {
    let given = std::env::var_os(TOKEN_FILE_VAR).filter(|v| !v.is_empty()).map(PathBuf::from);
    find_in(given, &[token_file(settings, port), token_file(None, port)], port)
}

/// [`find`], with the file the variable names (`given`) and the default places (`candidates`).
fn find_in(given: Option<PathBuf>, candidates: &[PathBuf], port: u16) -> Result<String, String> {
    let Some(path) = given.or_else(|| newest(candidates)) else {
        return Err(format!(
            "no control token for port {port}: start SoundCraft with --control {port}, or set {TOKEN_FILE_VAR} to the file it printed"
        ));
    };
    file_access::unconfined(|| security::given_server_token(None, Some(&path))).map_err(|e| format!("{}: {e}", path.display()))
}

/// The most recently written of the files in `paths` that exist.
fn newest(paths: &[PathBuf]) -> Option<PathBuf> {
    paths
        .iter()
        .filter_map(|p| std::fs::metadata(p).ok().filter(std::fs::Metadata::is_file).map(|m| (m.modified().ok(), p)))
        .max_by_key(|(modified, _)| *modified)
        .map(|(_, p)| p.clone())
}

/// Removes the token file a run made ([`issue`]), when it quits: a later client finds no token
/// rather than an old one.
pub fn remove(path: &Path) {
    let _ = file_access::unconfined(|| std::fs::remove_file(path));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fresh folder for one test.
    fn folder(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("sc-control-token-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Every run gets a new token, and a client finds the current one.
    #[test]
    fn each_run_issues_a_new_token_that_clients_find() {
        let dir = folder("runs");
        let (file, first) = issue(Some(&dir), 7979).unwrap();
        assert!(file.starts_with(&dir));
        assert_eq!(find_in(None, std::slice::from_ref(&file), 7979), Ok(first.clone()));
        let (_, second) = issue(Some(&dir), 7979).unwrap();
        assert_ne!(first, second, "a new run reuses the old token");
        assert_eq!(find_in(None, std::slice::from_ref(&file), 7979), Ok(second));
        remove(&file);
        assert!(find_in(None, &[file], 7979).is_err(), "a token is found after its run quit");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A token an earlier run left in one place doesn't hide the current run's in the other; a
    /// file named by the variable wins over both.
    #[test]
    fn the_newest_token_file_wins_and_a_named_one_wins_over_it() {
        let (old_dir, new_dir, named_dir) = (folder("old"), folder("new"), folder("named"));
        let (old, _) = issue(Some(&old_dir), 7979).unwrap();
        let (current, token) = issue(Some(&new_dir), 7979).unwrap();
        let earlier = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        std::fs::OpenOptions::new().write(true).open(&old).unwrap().set_modified(earlier).unwrap();
        for order in [[old.clone(), current.clone()], [current.clone(), old.clone()]] {
            assert_eq!(find_in(None, &order, 7979), Ok(token.clone()));
        }
        let (named, named_token) = issue(Some(&named_dir), 7979).unwrap();
        assert_eq!(find_in(Some(named), &[old, current], 7979), Ok(named_token));
        for dir in [old_dir, new_dir, named_dir] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}
