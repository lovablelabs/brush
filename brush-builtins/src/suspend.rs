use std::io::Write;

use brush_core::{ExecutionExitCode, ExecutionResult, builtins};

/// Suspend the shell.
#[derive(winnow_args::Args)]
#[arg(disable_help_short, disable_version_flag, disable_help_subcommand)]
pub(crate) struct SuspendCommand {
    /// Force suspend login shells.
    #[arg(short = 'f')]
    force: bool,
}

brush_winnow_args_adapter::impl_parse_args!(SuspendCommand);

impl<SE: brush_core::ShellExtensions> builtins::Builtin<SE> for SuspendCommand {
    type Error = brush_core::Error;

    async fn execute(
        self,
        context: brush_core::ExecutionContext<'_, SE>,
    ) -> Result<ExecutionResult, Self::Error> {
        if context.shell.options().login_shell && !self.force {
            writeln!(
                context.stderr(),
                "{}login shell cannot be suspended",
                context.error_prolog()
            )?;
            return Ok(ExecutionExitCode::InvalidUsage.into());
        }

        // As in bash, only a shell with job control can be suspended and resumed.
        if !context.shell.options().enable_job_control {
            writeln!(
                context.stderr(),
                "{}{}: cannot suspend: no job control",
                context.error_prolog(),
                context.command_name
            )?;
            return Ok(ExecutionResult::general_error());
        }

        #[expect(clippy::cast_possible_wrap)]
        brush_core::sys::signal::kill_process(
            std::process::id() as i32,
            brush_core::traps::TrapSignal::Signal(nix::sys::signal::SIGSTOP),
        )?;

        Ok(ExecutionResult::success())
    }
}
