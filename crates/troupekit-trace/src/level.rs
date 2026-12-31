use crate::error::TraceError;
use std::fmt;
use std::str::FromStr;

/// How severe one record is, ordered from [`Level::Debug`] up to
/// [`Level::Error`].
///
/// A point or span is [`Level::Info`] unless [`trace!`](crate::trace) or
/// [`trace_span!`](crate::trace_span) is given another level, and a span
/// that fails ends at [`Level::Error`]. [`Level::as_str`] gives the name
/// used in JSON lines, and [`FromStr`] parses it back. Later releases may
/// add levels.
///
/// # Examples
///
/// ```
/// use troupekit_trace::Level;
///
/// assert!(Level::Warn > Level::Info);
/// assert_eq!(Level::default(), Level::Info);
/// ```
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[non_exhaustive]
pub enum Level {
    /// Detail for people working on the instrumented code.
    Debug,
    /// Normal progress.
    #[default]
    Info,
    /// Something was refused, retried or could not be used.
    Warn,
    /// Something failed.
    Error,
}

impl Level {
    /// Returns the lower-case name of the level, such as `"warn"`.
    ///
    /// The same name appears in the `level` key of every point and span
    /// record, and [`str::parse`] reads it back.
    ///
    /// # Examples
    ///
    /// ```
    /// use troupekit_trace::Level;
    ///
    /// assert_eq!(Level::Warn.as_str(), "warn");
    /// assert_eq!("warn".parse::<Level>(), Ok(Level::Warn));
    /// ```
    pub const fn as_str(self) -> &'static str {
        match self {
            Level::Debug => "debug",
            Level::Info => "info",
            Level::Warn => "warn",
            Level::Error => "error",
        }
    }
}

impl fmt::Display for Level {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Level {
    type Err = TraceError;

    fn from_str(text: &str) -> Result<Level, TraceError> {
        [Level::Debug, Level::Info, Level::Warn, Level::Error]
            .into_iter()
            .find(|level| level.as_str() == text)
            .ok_or_else(|| TraceError::unknown_level(text))
    }
}
