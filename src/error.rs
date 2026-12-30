//! Typed errors for `af` (task `dg-improve-errors`, Phase B slice 2).
//!
//! The crate deliberately keeps its runtime dependencies minimal (serde,
//! serde_json, sha2, ureq — see the ADR ethos), so there is NO thiserror and
//! NO anyhow here: the error enum is hand-rolled. Each variant names a
//! FAILURE CLASS the entry points report (config loading, git plumbing,
//! agent/gate subprocesses, validation, the state store) instead of an
//! opaque `String` or `Box<dyn Error>`, so callers can match on the class
//! while `Display` keeps the human-readable message byte-identical to the
//! strings the CLI has always printed.
//!
//! `Error: std::error::Error`, so `?` interop with `Box<dyn Error>`
//! boundaries (e.g. `src/main.rs`) keeps working unchanged.

use std::fmt;

/// One typed failure of the `af` pipeline.
///
/// The `String`-carrying variants keep their messages VERBATIM (no prefix):
/// `load().map_err(|e| e.to_string())` must round-trip to exactly the string
/// the pre-typed entry points returned, or the contract tests that pin CLI
/// wording would drift.
#[derive(Debug)]
pub enum Error {
    /// Filesystem I/O (reading a config, writing state).
    Io(std::io::Error),
    /// JSON parse/serialize failure.
    Json(serde_json::Error),
    /// A config file is malformed or an entry is unusable.
    Config(String),
    /// A git plumbing operation failed (worktree, fetch, reset, merge).
    Git(String),
    /// An agent-CLI or gate subprocess failed in a way af must report.
    Subprocess(String),
    /// A semantic rule was violated (validation, launch preflight).
    Validation(String),
    /// The state/receipt store could not be read or written.
    State(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => write!(f, "{e}"),
            Error::Json(e) => write!(f, "{e}"),
            Error::Config(m)
            | Error::Git(m)
            | Error::Subprocess(m)
            | Error::Validation(m)
            | Error::State(m) => {
                write!(f, "{m}")
            }
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io(e) => Some(e),
            Error::Json(e) => Some(e),
            Error::Config(_)
            | Error::Git(_)
            | Error::Subprocess(_)
            | Error::Validation(_)
            | Error::State(_) => None,
        }
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e)
    }
}

impl From<serde_json::Error> for Error {
    fn from(e: serde_json::Error) -> Self {
        Error::Json(e)
    }
}

/// The crate-wide result alias for typed failures (used by the typed entry
/// points: `config::load_typed`, `run::preflight`, the execute plumbing).
pub type Result<T> = std::result::Result<T, Error>;

#[cfg(test)]
mod testing {
    //! Display/From/source contract of [`Error`] (task dg-improve-errors):
    //! the message of every `String` variant round-trips VERBATIM through
    //! `to_string()` — that is what keeps the CLI wording (and the contract
    //! tests pinning it) stable across the typed-error migration.

    use super::Error;
    use std::error::Error as _;

    #[test]
    fn display_round_trips_every_variant_verbatim() {
        let cases: Vec<(Error, &str)> = vec![
            (
                Error::Config("read tasks.json: boom".into()),
                "read tasks.json: boom",
            ),
            (
                Error::Git("fetch into refs/x failed".into()),
                "fetch into refs/x failed",
            ),
            (Error::Subprocess("ssh exited 255".into()), "ssh exited 255"),
            (
                Error::Validation("AF_STATE_DIR must be absolute".into()),
                "AF_STATE_DIR must be absolute",
            ),
            (
                Error::State("receipt store unreadable".into()),
                "receipt store unreadable",
            ),
            (
                Error::Io(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "no such file",
                )),
                "no such file",
            ),
            (
                Error::Json(serde_json::from_str::<serde_json::Value>("{").unwrap_err()),
                "EOF while parsing an object at line 1 column 1",
            ),
        ];
        for (err, expected) in cases {
            assert_eq!(err.to_string(), expected, "Display must be verbatim");
        }
    }

    #[test]
    fn from_conversions_wrap_the_underlying_errors() {
        let io = std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied");
        let wrapped: Error = io.into();
        assert!(matches!(wrapped, Error::Io(_)));
        assert_eq!(wrapped.to_string(), "denied");

        let json = serde_json::from_str::<serde_json::Value>("not json").unwrap_err();
        let wrapped: Error = json.into();
        assert!(matches!(wrapped, Error::Json(_)));
    }

    #[test]
    fn source_exposes_the_underlying_error_for_io_and_json_only() {
        let io: Error = std::io::Error::other("x").into();
        assert!(io.source().is_some());
        let json: Error = serde_json::from_str::<serde_json::Value>("[")
            .unwrap_err()
            .into();
        assert!(json.source().is_some());
        assert!(Error::Config("c".into()).source().is_none());
        assert!(Error::Git("g".into()).source().is_none());
        assert!(Error::Subprocess("s".into()).source().is_none());
        assert!(Error::Validation("v".into()).source().is_none());
        assert!(Error::State("st".into()).source().is_none());
    }

    #[test]
    fn error_works_at_a_box_dyn_error_boundary() {
        // `?` interop with `Box<dyn Error>` functions (src/main.rs style).
        fn boundary() -> Result<(), Box<dyn std::error::Error>> {
            Err(Error::Validation("nope".into()))?;
            Ok(())
        }
        let e = boundary().unwrap_err();
        assert_eq!(e.to_string(), "nope");
    }
}
