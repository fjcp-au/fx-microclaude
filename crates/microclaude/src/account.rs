//! The Claude Code account this core runs `claude` under (`docs/claude-accounts.md` in
//! fx-microprotocol; the design is arch's `2026-11-27-claude-accounts-design.md`).
//!
//! - **An account is a config directory:** `default` is `~/.claude` (`CLAUDE_CONFIG_DIR` left
//!   unset, exactly as before accounts); any other is the recorded directory, put in
//!   `CLAUDE_CONFIG_DIR` after the scrub
//! - **The record** is `$(user-state)/claude-accounts.json`, written only by the account commands
//!   and read here leniently: a missing or damaged file is `default` alone, active (a damaged one,
//!   or an active name it does not record, is logged and shown once, `report_damage`, so it is not silent)
//! - **The active account is read before each turn** (`Acct::active`); a core whose `claude` runs
//!   under another one stops it and starts it again on the same session. A turn in flight finishes
//!   under the account it began with
//! - **The login** of an account is in the keychain service named from its directory
//!   (`keychain_service`), else in `<dir>/.credentials.json`; a token is never kept or logged here

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};

use microprotocol_util::claude_accounts as record;

/// the environment variable Claude Code reads its config directory from
pub const CONFIG_DIR_ENV: &str = "CLAUDE_CONFIG_DIR";

/// an account as this core runs it: its name and config directory
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Acct {
    pub name: String,
    pub dir: PathBuf,
    home: PathBuf,
}

impl Acct {
    /// `default` under `home`
    pub fn default_in(home: &Path) -> Acct {
        Acct { name: record::DEFAULT_ACCOUNT.to_string(), dir: record::default_dir(home), home: home.to_path_buf() }
    }

    /// the account the record in `file` makes active, with `home` as the home directory. A record
    /// whose `active` names no account, or an unusable name, is `default`
    pub fn active_in(file: &Path, home: &Path) -> Acct {
        let accounts = record::read_from(file, home);
        let name = accounts.active.clone();
        match accounts.dir_of(&name) {
            Some(dir) if record::is_valid_name(&name) && !dir.as_os_str().is_empty() => Acct { name, dir, home: home.to_path_buf() },
            _ => Acct::default_in(home),
        }
    }

    /// the account the record in `file` makes active, and what is wrong with the record when it is
    /// damaged or its active name is not a recorded account (the account is then `default`)
    pub fn read_active(file: &Path, home: &Path) -> (Acct, Option<String>) {
        let damage = match record::try_read_from(file) {
            Err(reason) => Some(reason),
            Ok(None) => None,
            Ok(Some(accounts)) => {
                let name = &accounts.active;
                let usable = name == record::DEFAULT_ACCOUNT
                    || (record::is_valid_name(name) && accounts.dir_of(name).is_some_and(|d| !d.as_os_str().is_empty()));
                (!usable).then(|| format!("the active account {name:?} is not a recorded account"))
            }
        };
        (Acct::active_in(file, home), damage)
    }

    /// the active account, from `$(user-state)/claude-accounts.json`, without a word about a damaged record
    pub fn active_quiet() -> Acct {
        Acct::read_active(&record::path(), &microprotocol_util::locations::home_dir()).0
    }

    /// the active account; a damaged record is reported once, and the account is then `default`
    pub fn active() -> Acct {
        let (account, damage) = Acct::read_active(&record::path(), &microprotocol_util::locations::home_dir());
        if let Some(reason) = damage {
            report_damage(&reason);
        }
        account
    }

    /// whether this is `~/.claude`, which needs no `CLAUDE_CONFIG_DIR`: the same path however it is
    /// spelled (a trailing slash, a link)
    pub fn is_default(&self) -> bool {
        let default = record::default_dir(&self.home);
        self.dir == default || matches!((std::fs::canonicalize(&self.dir), std::fs::canonicalize(&default)), (Ok(a), Ok(b)) if a == b)
    }

    /// what the figures this account's turns produce are tagged with: its name
    pub fn tag(&self) -> String {
        self.name.clone()
    }

    /// run `cmd` under this account: `CLAUDE_CONFIG_DIR` set, except for `default`. Call it after
    /// the scrub, which strips the variable
    pub fn apply(&self, cmd: &mut Command) {
        if !self.is_default() {
            cmd.env(CONFIG_DIR_ENV, &self.dir);
        }
    }

    /// the keychain service holding this account's login
    pub fn keychain_service(&self) -> String {
        record::keychain_service_in(&self.dir, &self.home)
    }

    /// where this account's login is when the keychain has none
    pub fn credentials_file(&self) -> PathBuf {
        record::credentials_file(&self.dir)
    }

    /// how to sign in again, for the notice of a login that needs it: the account's own command
    /// when it is not the default one
    pub fn login_hint(&self) -> String {
        if self.is_default() {
            "log in again with `claude auth login` in a terminal".to_string()
        } else {
            format!("log in again with `fx-microharness --add-claude-account {}` in a terminal", self.name)
        }
    }
}

static DAMAGE_REPORTED: AtomicBool = AtomicBool::new(false);

/// log the damaged record and tell the harness, the first time only: the core runs the default
/// account meanwhile, which may not be the one the human meant
fn report_damage(reason: &str) {
    if DAMAGE_REPORTED.swap(true, Ordering::SeqCst) {
        return;
    }
    crate::log_event(crate::Level::Error, "claude-accounts-damaged", serde_json::json!({"reason": reason}));
    crate::send(&crate::error_notice(format!("[claude: the account record is damaged ({reason}); running under the default account]")));
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOME: &str = "/h";

    fn record_in(dir: &tempfile::TempDir, text: &str) -> PathBuf {
        let file = dir.path().join(record::FILE_NAME);
        std::fs::write(&file, text).unwrap();
        file
    }

    #[test]
    fn no_record_is_the_default_account() {
        let dir = tempfile::tempdir().unwrap();
        let acct = Acct::active_in(&dir.path().join(record::FILE_NAME), Path::new(HOME));
        assert_eq!(acct, Acct::default_in(Path::new(HOME)));
        assert!(acct.is_default());
        assert_eq!(acct.keychain_service(), "Claude Code-credentials");
        let mut cmd = Command::new("true");
        acct.apply(&mut cmd);
        assert_eq!(cmd.get_envs().count(), 0, "default leaves CLAUDE_CONFIG_DIR unset");
    }

    #[test]
    fn the_active_account_is_run_under_its_directory() {
        let dir = tempfile::tempdir().unwrap();
        let file = record_in(&dir, r#"{"active":"work","accounts":{"default":{"dir":"/h/.claude"},"work":{"dir":"/h/.claude-work"}}}"#);
        let acct = Acct::active_in(&file, Path::new(HOME));
        assert_eq!((acct.name.as_str(), acct.dir.as_path()), ("work", Path::new("/h/.claude-work")));
        assert!(!acct.is_default());
        assert_eq!(acct.keychain_service(), record::keychain_service_in(Path::new("/h/.claude-work"), Path::new(HOME)));
        assert!(acct.keychain_service().starts_with("Claude Code-credentials-"));
        assert_eq!(acct.credentials_file(), Path::new("/h/.claude-work/.credentials.json"));
        let mut cmd = Command::new("true");
        acct.apply(&mut cmd);
        let envs: Vec<_> = cmd.get_envs().collect();
        assert_eq!(envs, [(std::ffi::OsStr::new(CONFIG_DIR_ENV), Some(std::ffi::OsStr::new("/h/.claude-work")))]);
    }

    #[test]
    fn an_active_name_with_no_account_or_a_bad_one_is_the_default() {
        let dir = tempfile::tempdir().unwrap();
        for text in [r#"{"active":"gone","accounts":{"default":{"dir":"/h/.claude"}}}"#,
                     r#"{"active":"../x","accounts":{"../x":{"dir":"/etc"},"default":{"dir":"/h/.claude"}}}"#,
                     "{not json"] {
            let file = record_in(&dir, text);
            assert_eq!(Acct::active_in(&file, Path::new(HOME)), Acct::default_in(Path::new(HOME)), "{text}");
        }
    }

    #[test]
    fn another_spelling_of_the_default_directory_is_still_the_default() {
        for dir in ["/h/.claude/", "/h/./.claude", "/h/.claude"] {
            let acct = Acct { name: "default".into(), dir: PathBuf::from(dir), home: PathBuf::from(HOME) };
            assert!(acct.is_default(), "{dir}");
            let mut cmd = Command::new("true");
            acct.apply(&mut cmd);
            assert_eq!(cmd.get_envs().count(), 0, "{dir}");
        }
        // a link to it is the same directory
        let tmp = tempfile::tempdir().unwrap();
        let home = std::fs::canonicalize(tmp.path()).unwrap();
        std::fs::create_dir(home.join(".claude")).unwrap();
        std::os::unix::fs::symlink(home.join(".claude"), home.join("alias")).unwrap();
        assert!(Acct { name: "default".into(), dir: home.join("alias"), home: home.clone() }.is_default());
        assert!(!Acct { name: "work".into(), dir: home.join(".claude-work"), home }.is_default());
    }

    #[test]
    fn a_damaged_record_is_told_apart_from_a_missing_or_a_good_one() {
        let dir = tempfile::tempdir().unwrap();
        let home = Path::new(HOME);
        assert_eq!(Acct::read_active(&dir.path().join(record::FILE_NAME), home).1, None, "missing");
        let good = record_in(&dir, r#"{"active":"work","accounts":{"work":{"dir":"/h/.claude-work"}}}"#);
        assert_eq!(Acct::read_active(&good, home).1, None);
        let only_default = record_in(&dir, r#"{"active":"default","accounts":{"work":{"dir":"/h/.claude-work"}}}"#);
        assert_eq!(Acct::read_active(&only_default, home).1, None);
        for text in ["{not json", r#"{"active":"gone","accounts":{"work":{"dir":"/h/.claude-work"}}}"#,
                     r#"{"active":"../x","accounts":{"../x":{"dir":"/etc"}}}"#] {
            let file = record_in(&dir, text);
            let (account, damage) = Acct::read_active(&file, home);
            assert!(damage.is_some(), "{text}");
            assert_eq!(account, Acct::default_in(home), "{text}");
        }
    }

    #[test]
    fn the_login_hint_names_the_account_unless_it_is_the_default() {
        let dir = tempfile::tempdir().unwrap();
        let file = record_in(&dir, r#"{"active":"work","accounts":{"work":{"dir":"/h/.claude-work"}}}"#);
        assert!(Acct::active_in(&file, Path::new(HOME)).login_hint().contains("fx-microharness --add-claude-account work"));
        assert!(Acct::default_in(Path::new(HOME)).login_hint().contains("claude auth login"));
    }
}
