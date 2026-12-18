//! Facilities for configuring trap handlers.

use std::collections::{HashMap, HashSet};
use std::fmt::Display;
use std::str::FromStr;

use itertools::Itertools as _;

use crate::{error, sys};

/// Type of signal that can be trapped in the shell.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum TrapSignal {
    /// A system signal.
    Signal(sys::signal::Signal),
    /// The `DEBUG` trap.
    Debug,
    /// The `ERR` trap.
    Err,
    /// The `EXIT` trap.
    Exit,
    /// The `RETURN` trp.
    Return,
}

#[cfg(feature = "serde")]
impl serde::Serialize for TrapSignal {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

#[cfg(feature = "serde")]
impl<'de> serde::Deserialize<'de> for TrapSignal {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        Self::try_from(s.as_str()).map_err(serde::de::Error::custom)
    }
}

impl Display for TrapSignal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl TrapSignal {
    /// Returns all possible values of [`TrapSignal`].
    pub fn iterator() -> impl Iterator<Item = Self> {
        const SIGNALS: &[TrapSignal] = &[TrapSignal::Debug, TrapSignal::Err, TrapSignal::Exit];

        let iter = itertools::chain!(
            SIGNALS.iter().copied(),
            sys::signal::Signal::iterator().map(TrapSignal::Signal)
        );

        iter
    }

    /// Converts [`TrapSignal`] into its corresponding signal name as a [`&'static str`](str)
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Signal(s) => s.as_str(),
            Self::Debug => "DEBUG",
            Self::Err => "ERR",
            Self::Exit => "EXIT",
            Self::Return => "RETURN",
        }
    }
}

/// Formats [`Iterator<Item = TrapSignal>`](TrapSignal)  to the provided writer.
///
/// # Arguments
///
/// * `f` - Any type that implements [`std::io::Write`].
/// * `it` - An iterator over the signals that will be formatted into the `f`.
pub fn format_signals(
    mut f: impl std::io::Write,
    it: impl Iterator<Item = TrapSignal>,
) -> Result<(), error::Error> {
    let it = it
        .filter_map(|s| i32::try_from(s).ok().map(|n| (s, n)))
        .sorted_by(|a, b| Ord::cmp(&a.1, &b.1))
        .format_with("\n", |s, f| f(&format_args!("{}) {}", s.1, s.0)));
    write!(f, "{it}")?;
    Ok(())
}

// implement s.parse::<TrapSignal>()
impl FromStr for TrapSignal {
    type Err = error::Error;
    fn from_str(s: &str) -> Result<Self, <Self as FromStr>::Err> {
        if let Ok(n) = s.parse::<i32>() {
            Self::try_from(n)
        } else {
            Self::try_from(s)
        }
    }
}

// from a signal number
impl TryFrom<i32> for TrapSignal {
    type Error = error::Error;
    fn try_from(value: i32) -> Result<Self, Self::Error> {
        // NOTE: DEBUG and ERR are real-time signals, defined based on NSIG or SIGRTMAX (is not
        // available on bsd-like systems),
        // and don't have persistent numbers across platforms, so we skip them here.
        Ok(match value {
            0 => Self::Exit,
            value => Self::Signal(
                sys::signal::Signal::try_from(value)
                    .map_err(|_| error::ErrorKind::InvalidSignal(value.to_string()))?,
            ),
        })
    }
}

// from a signal name
impl TryFrom<&str> for TrapSignal {
    type Error = error::Error;
    fn try_from(value: &str) -> Result<Self, Self::Error> {
        #[allow(unused_mut, reason = "only mutated on some platforms")]
        let mut s = value.to_ascii_uppercase();

        Ok(match s.as_str() {
            "DEBUG" => Self::Debug,
            "ERR" => Self::Err,
            "EXIT" => Self::Exit,
            "RETURN" => Self::Return,
            _ => {
                // Bash compatibility:
                // support for signal names without the `SIG` prefix, for example `HUP` -> `SIGHUP`
                if !s.starts_with("SIG") {
                    s.insert_str(0, "SIG");
                }
                sys::signal::Signal::from_str(s.as_str())
                    .map(TrapSignal::Signal)
                    .map_err(|_| error::ErrorKind::InvalidSignal(value.into()))?
            }
        })
    }
}

/// Error type used when failing to convert a `TrapSignal` to a number.
#[derive(Debug, Clone, Copy)]
pub struct TrapSignalNumberError;

impl TryFrom<TrapSignal> for i32 {
    type Error = TrapSignalNumberError;
    fn try_from(value: TrapSignal) -> Result<Self, Self::Error> {
        Ok(match value {
            TrapSignal::Signal(s) => s as Self,
            TrapSignal::Exit => 0,
            _ => return Err(TrapSignalNumberError),
        })
    }
}

/// A handler for a trap signal.
#[derive(Clone, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct TrapHandler {
    /// The source text of the command to invoke.
    pub command: String,
    /// Source information for where the trap handler was defined.
    pub source_info: crate::SourceInfo,
}

/// Configuration for trap handlers in the shell.
#[derive(Clone, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct TrapHandlerConfig {
    /// Registered handlers for traps; maps signal type to command.
    handlers: HashMap<TrapSignal, TrapHandler>,
    /// Set in a subshell while its `EXIT` handler is the one of the shell it came from:
    /// `trap` lists that handler, but the subshell does not run it.
    #[cfg_attr(feature = "serde", serde(skip))]
    exit_handler_is_inherited: bool,
    /// In a subshell: the signals whose handlers are those of the shell it came from.
    /// `trap` lists them, but the subshell takes those signals as an untrapped shell does.
    #[cfg_attr(feature = "serde", serde(skip))]
    inherited_signals: HashSet<TrapSignal>,
    /// The signals this shell ignores as part of a background job: without job control,
    /// bash's jobs ignore `SIGINT` and `SIGQUIT`. Removing their trap leaves them ignored.
    #[cfg_attr(feature = "serde", serde(skip))]
    job_ignored: HashSet<TrapSignal>,
    /// The signals that were ignored when this shell started, which it cannot trap.
    #[cfg_attr(feature = "serde", serde(skip))]
    ignored_on_entry: HashSet<TrapSignal>,
}

impl TrapHandlerConfig {
    /// Iterates over the registered handlers for trap signals.
    pub fn iter_handlers(&self) -> impl Iterator<Item = (TrapSignal, &TrapHandler)> {
        self.handlers
            .iter()
            .map(|(signal, handler)| (*signal, handler))
    }

    /// Tries to find the handler associated with the given signal.
    ///
    /// # Arguments
    ///
    /// * `signal_type` - The type of signal to get the handler for.
    pub fn get_handler(&self, signal_type: TrapSignal) -> Option<&TrapHandler> {
        self.handlers.get(&signal_type)
    }

    /// Returns whether a handler is registered for the given signal.
    pub fn handles(&self, signal_type: TrapSignal) -> bool {
        self.handlers.contains_key(&signal_type)
    }

    /// Returns whether this shell runs an `EXIT` handler when it ends: one that it set
    /// itself.
    pub fn runs_exit_handler(&self) -> bool {
        self.handles(TrapSignal::Exit) && !self.exit_handler_is_inherited
    }

    /// Returns the handlers of a subshell of the shell that has these.
    pub(crate) fn for_subshell(&self) -> Self {
        Self {
            handlers: self.handlers.clone(),
            exit_handler_is_inherited: self.handles(TrapSignal::Exit),
            // An ignored signal stays ignored in a subshell.
            inherited_signals: self
                .handlers
                .iter()
                .filter(|(signal, handler)| {
                    matches!(signal, TrapSignal::Signal(_)) && !handler.command.is_empty()
                })
                .map(|(signal, _)| *signal)
                .collect(),
            job_ignored: self.job_ignored.clone(),
            ignored_on_entry: self.ignored_on_entry.clone(),
        }
    }

    /// Makes this shell ignore `SIGINT` and `SIGQUIT`, as the shell of a background job
    /// does in bash without job control.
    pub(crate) fn ignore_interrupts_as_job(&mut self) {
        let interrupts = ["INT", "QUIT"].into_iter();
        self.job_ignored
            .extend(interrupts.filter_map(|name| TrapSignal::try_from(name).ok()));
    }

    /// Records signals that were ignored when this shell started: it cannot trap them.
    pub(crate) fn ignore_from_entry(&mut self, signals: impl IntoIterator<Item = TrapSignal>) {
        self.ignored_on_entry.extend(signals);
    }

    /// Returns whether this shell ignores the given signal, and so do the programs it
    /// starts.
    pub fn ignores(&self, signal: TrapSignal) -> bool {
        if self.ignored_on_entry.contains(&signal) {
            return true;
        }
        match self.handlers.get(&signal) {
            Some(handler) if !self.inherited_signals.contains(&signal) => {
                handler.command.is_empty()
            }
            _ => self.job_ignored.contains(&signal),
        }
    }

    /// Returns the numbers of the signals this shell ignores, in order.
    pub fn ignored_signal_numbers(&self) -> Vec<i32> {
        let mut numbers: Vec<i32> = self
            .handlers
            .keys()
            .chain(&self.job_ignored)
            .chain(&self.ignored_on_entry)
            .filter(|signal| matches!(signal, TrapSignal::Signal(_)) && self.ignores(**signal))
            .filter_map(|signal| i32::try_from(*signal).ok())
            .collect();
        numbers.sort_unstable();
        numbers.dedup();
        numbers
    }

    /// Returns the signals this shell acts on by itself, by number: `true` for one it
    /// ignores.
    pub(crate) fn own_signal_dispositions(&self) -> HashMap<i32, bool> {
        let handled = self
            .handlers
            .iter()
            .filter(|(signal, handler)| {
                matches!(signal, TrapSignal::Signal(_))
                    && !handler.command.is_empty()
                    && !self.inherited_signals.contains(signal)
                    && !self.ignored_on_entry.contains(signal)
            })
            .filter_map(|(signal, _)| Some((i32::try_from(*signal).ok()?, false)));
        let ignored = self
            .ignored_signal_numbers()
            .into_iter()
            .map(|number| (number, true));
        handled.chain(ignored).collect()
    }

    /// Registers a handler for a trap signal.
    ///
    /// # Arguments
    ///
    /// * `signal_type` - The type of signal to register a handler for.
    /// * `command` - The command to execute when the signal is trapped.
    /// * `source_info` - The source info for where the trap handler was defined.
    pub fn register_handler(
        &mut self,
        signal_type: TrapSignal,
        command: String,
        source_info: crate::SourceInfo,
    ) {
        if self.ignored_on_entry.contains(&signal_type) {
            return;
        }
        if signal_type == TrapSignal::Exit {
            self.exit_handler_is_inherited = false;
        }
        self.inherited_signals.remove(&signal_type);
        let _ = self.handlers.insert(
            signal_type,
            TrapHandler {
                command,
                source_info,
            },
        );
    }

    /// Removes handlers for a trap signal.
    ///
    /// # Arguments
    ///
    /// * `signal_type` - The type of signal to remove handlers for.
    pub fn remove_handlers(&mut self, signal_type: TrapSignal) {
        if self.ignored_on_entry.contains(&signal_type) {
            return;
        }
        if signal_type == TrapSignal::Exit {
            self.exit_handler_is_inherited = false;
        }
        self.inherited_signals.remove(&signal_type);
        self.handlers.remove(&signal_type);
    }
}
