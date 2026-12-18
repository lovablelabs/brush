use std::io::Write;

use brush_core::{ExecutionExitCode, ExecutionResult, builtins, error};

/// Wait for jobs to terminate.
#[derive(winnow_args::Args)]
#[arg(disable_help_short, disable_version_flag, disable_help_subcommand)]
pub(crate) struct WaitCommand {
    /// Wait for specified job to terminate (instead of change status).
    #[arg(short = 'f')]
    wait_for_terminate: bool,

    /// Wait for a single job to change status; if jobs are specified, waits for
    /// the first to change status, and otherwise waits for the next change.
    #[arg(short = 'n')]
    wait_for_first_or_next: bool,

    /// Name of variable to receive the job ID of the job whose status is indicated.
    #[arg(short = 'p', value_name = "VAR_NAME")]
    variable_to_receive_id: Option<String>,

    /// Process IDs or job specs to wait for.
    #[arg(positional)]
    ids: Vec<String>,
}

brush_winnow_args_adapter::impl_parse_args!(WaitCommand);

impl<SE: brush_core::ShellExtensions> builtins::Builtin<SE> for WaitCommand {
    type Error = brush_core::Error;

    async fn execute(
        self,
        mut context: brush_core::ExecutionContext<'_, SE>,
    ) -> Result<ExecutionResult, Self::Error> {
        let Some(job) = context.shell.owned_background_job().cloned() else {
            return self.wait_for(&mut context).await;
        };
        // In the shell of a background job, a signal that the shell traps ends the wait.
        tokio::select! {
            result = self.wait_for(&mut context) => result,
            signal = job.caught() => {
                Ok(ExecutionResult::new(128u8.wrapping_add(u8::try_from(signal).unwrap_or(0))))
            }
        }
    }
}

impl WaitCommand {
    async fn wait_for<SE: brush_core::ShellExtensions>(
        &self,
        context: &mut brush_core::ExecutionContext<'_, SE>,
    ) -> Result<ExecutionResult, brush_core::Error> {
        if self.wait_for_terminate {
            return error::unimp("wait -f");
        }
        if self.wait_for_first_or_next {
            if !self.ids.is_empty() {
                return error::unimp("wait -n with process IDs or job specs");
            }
            // With no job left to wait for, bash returns 127.
            return Ok(context
                .shell
                .jobs_mut()
                .wait_any()
                .await?
                .map_or_else(|| ExecutionResult::new(127), |r| r.exit_code.into()));
        }
        if self.variable_to_receive_id.is_some() {
            return error::unimp("wait -p");
        }

        let mut result = ExecutionResult::success();

        if !self.ids.is_empty() {
            for id in &self.ids {
                if id.starts_with('%') {
                    // It's a job spec.
                    if let Some(job) = context.shell.jobs_mut().resolve_job_spec(id) {
                        // Take the job's status, but not its control flow: an `exit` in a
                        // background job ends only that job.
                        result = job.wait().await?.exit_code.into();
                        let killed = killed_job(job);
                        report_killed_jobs(context, killed);
                    } else if let Some(exit_code) = context.shell.jobs_mut().take_finished_job(id) {
                        result = exit_code.into();
                    } else {
                        writeln!(
                            context.stderr(),
                            "{}{}: {}: no such job",
                            context.error_prolog(),
                            context.command_name,
                            id
                        )?;

                        result = ExecutionResult::new(127);
                    }
                } else if let Ok(pid) = id.parse::<i32>() {
                    let jobs = context.shell.jobs_mut();
                    if let Some(job) = jobs.job_with_pid(pid) {
                        result = job.wait().await?.exit_code.into();
                        let killed = killed_job(job);
                        report_killed_jobs(context, killed);
                    } else if let Some(exit_code) = jobs.finished_exit_code(pid) {
                        result = exit_code.into();
                    } else {
                        writeln!(
                            context.stderr(),
                            "{}{}: pid {pid} is not a child of this shell",
                            context.error_prolog(),
                            context.command_name
                        )?;

                        result = ExecutionResult::new(127);
                    }
                } else {
                    writeln!(
                        context.stderr(),
                        "{}{}: `{id}': not a pid or valid job spec",
                        context.error_prolog(),
                        context.command_name
                    )?;

                    result = ExecutionExitCode::GeneralError.into();
                }
            }
            context.shell.jobs_mut().forget_collected();
        } else {
            // Wait for all jobs.
            let mut jobs = context.shell.jobs_mut().wait_all().await?;
            let killed: Vec<_> = jobs.iter_mut().filter_map(killed_job).collect();
            report_killed_jobs(context, killed);

            if context.shell.options().enable_job_control {
                for job in jobs {
                    writeln!(context.stdout(), "{job}")?;
                }
            }
        }

        Ok(result)
    }
}

/// Takes how a signal killed a job that has ended, with the job's command, to report
/// once. bash says nothing of `SIGTERM`, `SIGINT` and `SIGPIPE` here.
fn killed_job(job: &mut brush_core::jobs::Job) -> Option<(brush_core::KilledBy, String)> {
    let mut killed = job.killed_by.take()?;
    // A job a signal was sent to is known by its own process ID.
    if killed.pid.is_none() {
        killed.pid = job.representative_pid();
    }
    let command = job
        .command_line
        .trim_end()
        .trim_end_matches('&')
        .trim_end()
        .to_owned();
    (killed.signal != SIGTERM).then_some((killed, command))
}

/// The number of `SIGTERM`, which is the same on every platform.
const SIGTERM: i32 = 15;

/// Reports the jobs that a signal killed, as bash does when `wait` collects them.
fn report_killed_jobs<SE: brush_core::ShellExtensions>(
    context: &brush_core::ExecutionContext<'_, SE>,
    killed: impl IntoIterator<Item = (brush_core::KilledBy, String)>,
) {
    for (killed, command) in killed {
        let (source_name, line) = context.shell.error_location();
        let report = brush_core::KilledCommand {
            killed,
            command,
            source_name,
            line,
            replaced_shell: false,
        };
        let _ = context
            .shell
            .report_killed_command(&mut context.stderr(), &report);
    }
}
