use std::error::Error;
use std::fmt;

const SHOWN_BYTES_MAX: usize = 64;

/// Errors from parsing trace settings, building a tracer or naming the log
/// folder.
///
/// Each variant names what was wrong. Later releases may add variants.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum TraceError {
    /// A category name matched no [`Trace`](crate::Trace); holds the name, cut to 64 bytes.
    UnknownTrace(String),
    /// A level name matched no [`Level`](crate::Level); holds the name, cut to 64 bytes.
    UnknownLevel(String),
    /// More than 64 trace names were given; holds the count.
    TooManyNames(usize),
    /// More than 1024 secrets to scrub were given; holds the count.
    TooManySecrets(usize),
    /// A tracer was built with neither a sink nor a log.
    MissingSink,
    /// A tracer was built from inside a sink write or flush.
    InsideSink,
    /// The folder given to [`set_log_dir`](crate::set_log_dir) was empty.
    EmptyLogDir,
    /// A relative log folder could not be made absolute, as when the current
    /// folder is gone.
    UnresolvedLogDir,
    /// The process-wide log already has another folder, or none.
    LogDirInUse,
}

impl TraceError {
    pub(crate) fn unknown(text: &str) -> TraceError {
        TraceError::UnknownTrace(crate::value::cut_to(text, SHOWN_BYTES_MAX).to_owned())
    }

    pub(crate) fn unknown_level(text: &str) -> TraceError {
        TraceError::UnknownLevel(crate::value::cut_to(text, SHOWN_BYTES_MAX).to_owned())
    }
}

impl fmt::Display for TraceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TraceError::UnknownTrace(name) => write!(f, "unknown trace category `{name}`"),
            TraceError::UnknownLevel(name) => write!(f, "unknown trace level `{name}`"),
            TraceError::TooManyNames(n) => write!(f, "{n} trace names, at most 64"),
            TraceError::TooManySecrets(n) => write!(f, "{n} scrubbed secrets, at most 1024"),
            TraceError::MissingSink => f.write_str("a tracer needs a sink or a log"),
            TraceError::InsideSink => {
                f.write_str("a tracer cannot be built inside a sink write or flush")
            }
            TraceError::EmptyLogDir => f.write_str("the log folder is an empty path"),
            TraceError::UnresolvedLogDir => f.write_str("the log folder cannot be made absolute"),
            TraceError::LogDirInUse => f.write_str(
                "the log already has another folder or none; name it before the first record",
            ),
        }
    }
}

impl Error for TraceError {}
