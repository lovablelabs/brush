//! I/O support for shell instances.

use std::io::Write;

use crate::{error, extensions, ioutils};

impl<SE: extensions::ShellExtensions> crate::Shell<SE> {
    /// Returns a value that can be used to write to the shell's currently configured
    /// standard output stream using `write!` et al.
    pub fn stdout(&self) -> impl std::io::Write + 'static {
        self.open_files.try_stdout().cloned().unwrap_or_else(|| {
            ioutils::FailingReaderWriter::new("standard output not available").into()
        })
    }

    /// Returns a value that can be used to write to the shell's currently configured
    /// standard error stream using `write!` et al.
    pub fn stderr(&self) -> impl std::io::Write + 'static {
        self.open_files.try_stderr().cloned().unwrap_or_else(|| {
            ioutils::FailingReaderWriter::new("standard error not available").into()
        })
    }

    /// Outputs `set -x` style trace output for a command. Intentionally does not return
    /// a result or error to avoid risk that a caller treats an error as fatal. Tracing
    /// failure should generally always be ignored to avoid interfering with execution
    /// flows.
    ///
    /// # Arguments
    ///
    /// * `command` - The command to trace.
    pub(crate) async fn trace_command<S: AsRef<str>>(
        &mut self,
        params: &crate::interp::ExecutionParameters,
        command: S,
    ) {
        // Expand the PS4 prompt variable to get our prefix; any error it reports goes to the
        // command's stderr, as in bash.
        let mut prefix = self
            .as_mut()
            .expand_prompt_var("PS4", "", params)
            .await
            .unwrap_or_default();

        // Add additional depth-based prefixes using the first character of PS4.
        let additional_depth = self.call_stack.script_source_depth() + self.substitution_depth();
        if let Some(c) = prefix.chars().next() {
            for _ in 0..additional_depth {
                prefix.insert(0, c);
            }
        }

        // Resolve which file descriptor to use for tracing. We default to stderr,
        // but if BASH_XTRACEFD is set and refers to a valid file descriptor, use that instead.
        let trace_file = if let Some((_, xtracefd_var)) = self.env.get("BASH_XTRACEFD")
            && let Ok(fd) = xtracefd_var
                .value()
                .to_cow_str(self)
                .parse::<super::ShellFd>()
            && let Some(file) = self.open_files.try_fd(fd)
        {
            Some(file.clone())
        } else {
            params.try_stderr(self)
        };

        // If we have a valid trace file, write to it.
        if let Some(mut trace_file) = trace_file {
            let _ = writeln!(trace_file, "{prefix}{}", command.as_ref());
        }
    }

    /// Displays the given error to the user, using the shell's error display mechanisms.
    ///
    /// # Arguments
    ///
    /// * `file_table` - The open file table to use for any file descriptor references.
    /// * `err` - The error to display.
    pub fn display_error(
        &self,
        file: &mut impl std::io::Write,
        err: &error::Error,
    ) -> Result<(), error::Error> {
        use crate::extensions::ErrorFormatter as _;
        let str = self.error_formatter.format_error(err, self);

        // A pipeline stage speaks after the stage before it is past where it would fail.
        self.start_order().cleared();

        // A background job that fails before it starts a program has no program's ID to
        // give `$!`, and says so when its shell has gone on, as a forked child does.
        let pending = self
            .own_background_pid
            .as_ref()
            .filter(|pid| self.start_order().is_job() && !pid.has_started());
        // The starter learns that the job will speak before the job's ID lets it go on,
        // and the job keeps `_spoken` until the message is out.
        let held_back = pending.and_then(|_| self.start_order().begin_hold_back());
        if let Some(pid) = pending {
            pid.settle_unused_if_pending();
        }
        let _spoken = held_back.map(crate::start_order::HeldBack::wait);
        write!(file, "{str}")?;

        Ok(())
    }

    /// Reports a command that a signal killed, as the shell's error formatter words it.
    ///
    /// # Arguments
    ///
    /// * `file` - Where to write the report: the shell's standard error.
    /// * `command` - The command and how it was killed.
    pub fn report_killed_command(
        &self,
        file: &mut impl std::io::Write,
        command: &crate::results::KilledCommand,
    ) -> Result<(), error::Error> {
        use crate::extensions::ErrorFormatter as _;
        let str = self.error_formatter.format_killed_command(command, self);
        write!(file, "{str}")?;

        Ok(())
    }

    /// Returns the text that goes before an error message a builtin writes itself.
    /// The shell's error formatter decides it.
    pub fn error_prolog(&self) -> String {
        use crate::extensions::ErrorFormatter as _;
        self.error_formatter.error_prolog(self)
    }

    /// Returns where bash says an error happened: the name it reports errors under,
    /// and the line of the command that is running, when there is one.
    ///
    /// The name is the file of the innermost function or script on the call stack,
    /// and the shell's own name when there is none.
    pub fn error_location(&self) -> (String, Option<usize>) {
        use crate::callstack::FrameType;

        let name = self
            .call_stack
            .iter()
            .find_map(|frame| match &frame.frame_type {
                FrameType::Function(call) => Some(call.function.source().source.clone()),
                FrameType::Script(call) => Some(call.source_info.source.clone()),
                FrameType::TrapHandler(_)
                | FrameType::Eval
                | FrameType::CommandString
                | FrameType::InteractiveSession => None,
            })
            .filter(|name| !name.is_empty())
            .or_else(|| self.current_shell_name().map(|name| name.into_owned()))
            .unwrap_or_default();
        let line = self
            .call_stack
            .current_frame()
            .and_then(|frame| frame.current_line());

        (name, line)
    }

    /// Ends a subshell (a `( … )` command, or a pipeline stage that runs in a
    /// shell of its own) with its body's result, returning what leaves it:
    /// its exit status, and nothing else. An error is reported on the
    /// standard error `stderr` returns, if it's open, and its exit code is the
    /// status. Whatever else the result would do to a shell (exit it, return
    /// from a function, break a loop) ends the subshell alone.
    pub(crate) fn end_subshell<W: std::io::Write>(
        &self,
        result: Result<crate::ExecutionResult, error::Error>,
        stderr: impl FnOnce() -> Option<W>,
    ) -> crate::ExecutionResult {
        let exit_code = match result {
            Ok(result) => result.exit_code,
            Err(error) => {
                if let Some(mut stderr) = stderr() {
                    let _ = self.display_error(&mut stderr, &error);
                }
                crate::ExecutionExitCode::from(&error)
            }
        };
        crate::ExecutionResult::from(exit_code)
    }
}
