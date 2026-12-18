//! Trap handling for the shell.

use crate::{ExecutionParameters, ExecutionResult, ProcessGroupPolicy, error, traps::TrapSignal};

impl<SE: crate::extensions::ShellExtensions> crate::Shell<SE> {
    /// Runs any exit steps for the shell.
    ///
    /// This currently includes invoking the `EXIT` trap handler, if any. If the handler
    /// exits the shell, its exit status becomes the shell's last exit status.
    pub async fn on_exit(&mut self) -> Result<(), error::Error> {
        self.run_exit_trap().await?;
        Ok(())
    }

    /// Invokes the `EXIT` trap handler, if any. If the handler exits the shell, returns
    /// the status it exits with, having made it the shell's last exit status.
    pub(crate) async fn run_exit_trap(&mut self) -> Result<Option<u8>, error::Error> {
        if self.is_policy_aborted() {
            return Ok(Some(125));
        }
        if !self.traps.runs_exit_handler() {
            return Ok(None);
        }

        let result = self
            .invoke_trap_handler(TrapSignal::Exit, &self.default_exec_params())
            .await?;

        if result.is_exit() {
            let status = result.exit_code.into();
            self.set_last_exit_status(status);
            Ok(Some(status))
        } else {
            Ok(None)
        }
    }

    /// Runs the `EXIT` trap that this subshell set, if any, when the subshell ends with
    /// `result`. Returns the result of the subshell: the status of an `exit` in the trap,
    /// or else `result`.
    pub(crate) async fn run_subshell_exit_trap(
        &mut self,
        params: &ExecutionParameters,
        result: Result<ExecutionResult, error::Error>,
    ) -> Result<ExecutionResult, error::Error> {
        if !self.traps.runs_exit_handler() || self.is_policy_aborted() {
            return result;
        }
        if let Ok(result) = &result {
            self.set_last_exit_status(result.exit_code.into());
        }
        match self.invoke_trap_handler(TrapSignal::Exit, params).await {
            Ok(trap_result) if trap_result.is_exit() => {
                Ok(ExecutionResult::new(trap_result.exit_code.into()))
            }
            _ => result,
        }
    }

    /// Invokes the handler registered for `signal`, if any.
    ///
    /// Behavior varies by signal type:
    ///
    /// * **Per-signal recursion guard** — each trap guards against its own self-recursion, but
    ///   different traps *can* fire from within each other's handlers (matching bash semantics).
    ///
    /// * **Inheritance** — in functions and subshells, some traps are only inherited when the
    ///   corresponding shell option is enabled (e.g. `errtrace` / `set -E` for `ERR`, `functrace` /
    ///   `set -T` for `DEBUG`/`RETURN`).
    ///
    /// * **`$?` preservation** — `last_exit_status` is saved before and restored after the handler
    ///   runs so the trap does not clobber the status that triggered it.
    ///
    /// # Arguments
    ///
    /// * `signal`: Signal to run handler for.
    ///
    /// * `params`: Execution parameters to use for handler.
    pub(crate) async fn invoke_trap_handler(
        &mut self,
        signal: TrapSignal,
        params: &ExecutionParameters,
    ) -> Result<ExecutionResult, error::Error> {
        if self.is_policy_aborted() {
            let mut aborted = ExecutionResult::new(125);
            aborted.next_control_flow = crate::results::ExecutionControlFlow::ExitShell;
            return Ok(aborted);
        }
        // Per-signal self-recursion guard: don't re-enter a trap that is
        // already being handled. Different traps *can* fire from each
        // other's handlers (e.g. ERR inside EXIT, EXIT inside ERR).
        if self.call_stack().is_trap_signal_active(signal) {
            return Ok(ExecutionResult::success());
        }

        // Don't fire traps that have been explicitly suppressed (e.g. DEBUG
        // during programmable completion).
        if self.call_stack().is_trap_delivery_suppressed() {
            return Ok(ExecutionResult::success());
        }

        // In functions and subshells, some traps are only inherited when the
        // corresponding option is enabled.
        if (self.in_function() || self.is_subshell())
            && !self.is_trap_inherited_in_current_scope(signal)
        {
            return Ok(ExecutionResult::success());
        }

        self.run_trap_handler(signal, params).await
    }

    /// Acts on a signal that the shell sends to itself, as the shell process would on
    /// receiving it: runs the trap for it, ignores it, or ends the shell.
    ///
    /// Returns `None` for a signal that the process must receive for real, such as one
    /// that stops or kills it. A returned result that exits the shell has the status of a
    /// process that the signal ended.
    pub async fn deliver_own_signal(
        &mut self,
        signal: TrapSignal,
        params: &ExecutionParameters,
    ) -> Result<Option<ExecutionResult>, error::Error> {
        use crate::sys::signal::Signal;

        let TrapSignal::Signal(real_signal) = signal else {
            return Ok(None);
        };
        if matches!(
            real_signal,
            Signal::SIGKILL
                | Signal::SIGSTOP
                | Signal::SIGTSTP
                | Signal::SIGTTIN
                | Signal::SIGTTOU
                | Signal::SIGCONT
        ) {
            return Ok(None);
        }

        if let Some(handler) = self.traps.get_handler(signal) {
            // An empty trap ignores the signal.
            if handler.command.is_empty() {
                return Ok(Some(ExecutionResult::success()));
            }
            let result = self.invoke_trap_handler(signal, params).await?;
            return Ok(Some(if result.is_exit() {
                result
            } else {
                ExecutionResult::success()
            }));
        }

        if matches!(
            real_signal,
            Signal::SIGCHLD | Signal::SIGURG | Signal::SIGWINCH
        ) {
            return Ok(Some(ExecutionResult::success()));
        }

        // A shell whose host does not take the process's signals must receive it for real.
        if !self
            .execution_guard()
            .is_some_and(|guard| guard.handles_process_signals())
        {
            return Ok(None);
        }

        #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let mut ended = ExecutionResult::new(128u8.wrapping_add(real_signal as i32 as u8));
        ended.next_control_flow = crate::results::ExecutionControlFlow::ExitShell;
        Ok(Some(ended))
    }

    /// Returns whether a signal that this shell traps was sent to the background job it is
    /// the shell of, and its handler has yet to run.
    pub(crate) fn has_caught_job_signal(&self) -> bool {
        self.owned_background_job()
            .is_some_and(crate::jobs::BackgroundPid::has_caught)
    }

    /// Runs the handlers of the trapped signals that were sent to the background job this
    /// shell is the shell of. Returns the result of a handler that exits the shell.
    pub async fn run_caught_job_traps(
        &mut self,
        params: &ExecutionParameters,
    ) -> Result<Option<ExecutionResult>, error::Error> {
        while let Some(number) = self
            .owned_background_job()
            .and_then(crate::jobs::BackgroundPid::take_caught)
        {
            let Ok(signal) = TrapSignal::try_from(number) else {
                continue;
            };
            let result = self.invoke_trap_handler(signal, params).await?;
            if result.is_exit() {
                // The handler's `exit` is what the shell ends with, not the status before it.
                self.set_last_exit_status(u8::from(result.exit_code));
                return Ok(Some(result));
            }
        }
        Ok(None)
    }

    /// Runs the `RETURN` trap when a function returns, if the function set one.
    pub(crate) async fn run_return_trap(&mut self, params: &ExecutionParameters) {
        if self.is_policy_aborted()
            || self.call_stack().is_trap_signal_active(TrapSignal::Return)
            || self.call_stack().is_trap_delivery_suppressed()
        {
            return;
        }
        let _ = self.run_trap_handler(TrapSignal::Return, params).await;
    }

    async fn run_trap_handler(
        &mut self,
        signal: TrapSignal,
        params: &ExecutionParameters,
    ) -> Result<ExecutionResult, error::Error> {
        let Some(handler) = self.traps.get_handler(signal).cloned() else {
            return Ok(ExecutionResult::success());
        };

        let mut params = params.clone();
        params.process_group_policy = ProcessGroupPolicy::SameProcessGroup;

        // The guard leaves the handler, restoring `$?`, once this finishes -- or is cancelled.
        self.enter_nested_eval();
        let res = self
            .enter_trap_handler(signal, Some(&handler))
            .run_string(&handler.command, &handler.source_info, &params)
            .await;
        self.exit_nested_eval();
        res
    }

    /// Returns whether the given trap signal is inherited in the current
    /// function or subshell scope.
    fn is_trap_inherited_in_current_scope(&self, signal: TrapSignal) -> bool {
        match signal {
            TrapSignal::Err => self.options().shell_functions_inherit_err_trap,
            TrapSignal::Debug | TrapSignal::Return => {
                self.options()
                    .shell_functions_inherit_debug_and_return_traps
            }
            // EXIT and system signals are always inherited — i.e. their visibility is
            // not gated by errtrace/functrace options. (The actual trap *state* for
            // subshells is managed separately via `Shell::clone`.)
            TrapSignal::Exit | TrapSignal::Signal(_) => true,
        }
    }
}
