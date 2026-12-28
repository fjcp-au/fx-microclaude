//! Claude Code's seatbelt profile: the shared core cage
//! (`microprotocol_util::cage`, as fx-microharness cages fx-microloop), plus what
//! Claude Code needs beyond it.
//!
//! Claude runs with no built-in tools, so its cage only has to fit Claude
//! itself and the fx-nanomcp relay it spawns:
//!
//! - **network:** the cage's: the session proxy (`localhost:PORT`) and the
//!   toolbox's Unix socket. Nothing else: the proxy decides which hosts Claude
//!   reaches.
//! - **home:** unreadable but for the cage's own paths, Claude's config
//!   (`~/.claude*`), the login keychain, its install, the relay, the working
//!   dir and the temp dir: Claude runs on this machine's login.
//! - **writes:** the cage's `/dev`, `~/.claude*`, the working dir, the temp
//!   dir and the relay's log folder, `logs/fx-nanomcp/` (only that folder:
//!   the cage can't create `logs/` above it, so the core makes it first).
//! - **processes:** allowed: Claude spawns the relay and its own children.
//!
//! Everything else is left at seatbelt's default (allowed): Claude is a
//! process we trust to behave; the cage is about what it can reach.

use std::path::{Path, PathBuf};

use microprotocol_util::cage::{self, Cage, Filter};

pub struct Paths<'a> {
    pub claude: &'a str,
    pub relay: &'a str,
    pub socket: &'a str,
    pub cwd: &'a str,
    pub proxy_port: Option<u16>,
    /// the relay's log folder, which must exist; `None` when it couldn't be made
    pub relay_logs: Option<PathBuf>,
}

/// the relay's log folder, `$(user-state)/logs/fx-nanomcp/`, made (0700) if it is not there
pub fn make_relay_logs() -> std::io::Result<PathBuf> {
    let dir = microprotocol_log::log_dir("fx-nanomcp")?;
    make_private(&dir)?;
    Ok(dir)
}

fn make_private(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)
}

fn real(path: &str) -> Result<String, String> {
    cage::real(Path::new(path))
}

fn parent(path: &str) -> String {
    Path::new(path).parent().map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|| "/".into())
}

pub fn profile(p: &Paths) -> Result<String, String> {
    let home = cage::real(&microprotocol_util::locations::home_dir())?;
    // Claude's own config, read and written
    let own = Filter::Regex(format!("^{}/\\.claude", cage::regex_escape(&home)));
    let mut writes = vec![Filter::Subpath(real(p.cwd)?), Filter::Subpath(cage::real(&std::env::temp_dir())?), own];
    if let Some(logs) = &p.relay_logs {
        writes.push(Filter::Subpath(cage::real(logs)?));
    }
    let mut reads = vec![Filter::Subpath(parent(&real(p.claude)?)), Filter::Literal(real(p.relay)?),
                         Filter::Subpath(format!("{home}/Library/Keychains"))];
    reads.extend(writes.iter().cloned());
    Cage { proxy_port: p.proxy_port, socket: PathBuf::from(p.socket), reads, writes, exec_only: None }.profile()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture {
        _dir:   tempfile::TempDir,
        root:   String,
        claude: String,
        relay:  String,
        socket: String,
        cwd:    String,
    }

    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let root = real(&dir.path().to_string_lossy()).unwrap();
        for sub in ["bin", "run", "work"] {
            std::fs::create_dir(format!("{root}/{sub}")).unwrap();
        }
        for file in ["bin/claude", "bin/relay"] {
            std::fs::write(format!("{root}/{file}"), "").unwrap();
        }
        Fixture { claude: format!("{root}/bin/claude"), relay:  format!("{root}/bin/relay"),
                  socket: format!("{root}/run/s.sock"), cwd:    format!("{root}/work"),
                  root, _dir: dir }
    }

    fn paths(f: &Fixture, proxy_port: Option<u16>) -> Paths<'_> {
        Paths { claude: &f.claude, relay: &f.relay, socket: &f.socket, cwd: &f.cwd, proxy_port, relay_logs: None }
    }

    #[test]
    fn the_relays_log_folder_is_writable_in_the_cage() {
        let f = fixture();
        let logs = format!("{}/logs/fx-nanomcp", f.root);
        std::fs::create_dir_all(&logs).unwrap();
        let with = profile(&Paths { relay_logs: Some(logs.clone().into()), ..paths(&f, None) }).unwrap();
        assert!(with.contains(&format!("(subpath \"{logs}\")")), "{with}");
        // only that folder, never the `logs/` above it
        assert!(!with.contains(&format!("(subpath \"{}/logs\")", f.root)), "{with}");
        assert!(!profile(&paths(&f, None)).unwrap().contains("fx-nanomcp"));
    }

    #[test]
    fn the_log_folder_is_made_with_its_parents_and_private() {
        use std::os::unix::fs::PermissionsExt;
        let f = fixture();
        let dir = PathBuf::from(format!("{}/state/logs/fx-nanomcp", f.root));
        make_private(&dir).unwrap();
        make_private(&dir).unwrap(); // already there: fine
        assert_eq!(std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
    }

    #[test]
    fn the_only_widening_is_the_ancestors_metadata() {
        let f = fixture();
        for port in [Some(8123), None] {
            let profile = profile(&paths(&f, port)).unwrap();
            // the named paths' ancestors under home may be stat'ed (`realpath` walks
            // them), never listed or read
            let home = real(&microprotocol_util::locations::home_dir().to_string_lossy()).unwrap();
            let mut lines = profile.lines().skip_while(|l| *l != "(allow file-read-metadata");
            lines.next();
            for row in lines.take_while(|l| *l != ")").map(str::trim) {
                let path = row.strip_prefix("(literal \"").and_then(|r| r.strip_suffix("\")")).unwrap();
                assert!(path.starts_with(&format!("{home}/")), "{row}");
            }
        }
    }

    #[test]
    fn the_profile_names_what_claude_may_reach() {
        let f = fixture();
        let root = &f.root;
        let profile = profile(&paths(&f, Some(8123))).unwrap();
        let home = real(&microprotocol_util::locations::home_dir().to_string_lossy()).unwrap();
        for expected in [
            "(version 1)\n(allow default)\n(deny network*)\n",
            "(allow network-outbound (remote ip \"localhost:8123\"))",
            &format!("(remote unix-socket (path-literal \"{root}/run/s.sock\"))"),
            &format!("(deny file-read* (subpath \"{home}\"))"),
            &format!("(subpath \"{root}/bin\")"),
            &format!("(literal \"{root}/bin/relay\")"),
            &format!("(subpath \"{root}/work\")"),
            &format!("(subpath \"{root}/run\")"),
            &format!("(subpath \"{home}/Library/Keychains\")"),
            &format!("(regex #\"^{}/\\.claude\")", cage::regex_escape(&home)),
            "(subpath \"/dev\")",
        ] {
            assert!(profile.contains(expected), "missing {expected} in\n{profile}");
        }
        // Claude spawns the relay and its own children
        assert!(!profile.contains("process-exec") && !profile.contains("process-fork"), "{profile}");
        // the socket need not exist yet: only its directory is resolved
        assert!(!Path::new(&f.socket).exists());
    }

    #[test]
    fn without_a_proxy_port_there_is_no_network() {
        let f = fixture();
        let profile = profile(&paths(&f, None)).unwrap();
        assert!(!profile.contains("remote ip"), "{profile}");
        assert!(profile.contains("(deny network*)"), "{profile}");
    }

    // outside the sandbox: nests sandbox-exec, which the sandbox refuses (docs/testing.md)
    #[test]
    fn outside_seatbelt_accepts_the_profile() {
        let f = fixture();
        let profile = profile(&paths(&f, Some(8123))).unwrap();
        let status = std::process::Command::new(cage::SANDBOX_EXEC).args(["-p", &profile, "/usr/bin/true"]).status().unwrap();
        assert!(status.success(), "sandbox-exec refused\n{profile}");
    }

    #[test]
    fn unresolvable_paths_are_refused() {
        let f = fixture();
        let missing = format!("{}/nope", f.root);
        let err = profile(&Paths { relay: &missing, ..paths(&f, None) }).unwrap_err();
        assert!(err.starts_with(&format!("cannot resolve {missing}: ")), "{err}");
        let err = profile(&Paths { socket: "/no/such/dir/s.sock", ..paths(&f, None) }).unwrap_err();
        assert!(err.starts_with("cannot resolve /no/such/dir: "), "{err}");
    }

    #[test]
    fn paths_that_would_break_the_profile_are_refused() {
        let f = fixture();
        for name in ["q\"uote", "back\\slash"] {
            let odd = format!("{}/{name}", f.root);
            std::fs::create_dir(&odd).unwrap();
            assert_eq!(real(&odd).unwrap_err(), format!("unsupported character in path {odd}"));
            assert!(profile(&Paths { cwd: &odd, ..paths(&f, None) }).is_err());
        }
    }

    #[test]
    fn parents() {
        assert_eq!(parent("/a/b/c"), "/a/b");
        assert_eq!(parent("/a"), "/");
        assert_eq!(parent("/"), "/");
        assert_eq!(parent("bare"), "");
    }
}
