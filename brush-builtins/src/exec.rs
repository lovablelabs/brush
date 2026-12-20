use std::borrow::Cow;
use std::io::Write as _;

use brush_core::{
    ExecutionControlFlow, ExecutionExitCode, ExecutionResult, builtins, commands,
    extensions::ProcessLauncher as _,
};

/// Exec the provided command.
#[derive(winnow_args::Args)]
#[arg(disable_help_short, disable_version_flag, disable_help_subcommand)]
pub(crate) struct ExecCommand {
    /// Exec command with an empty environment.
    #[arg(short = 'c')]
    empty_environment: bool,

    /// Exec command as a login shell.
    #[arg(short = 'l')]
    exec_as_login: bool,

    /// Pass given name as zeroth argument to command.
    #[arg(short = 'a', value_name = "NAME", allow_hyphen_values)]
    name_for_argv0: Option<String>,

    /// Command and args.
    #[arg(positional, double_dash = "automatic")]
    args: Vec<String>,
}

brush_winnow_args_adapter::impl_parse_args!(ExecCommand);

/// Reports that `program` could not be started, as bash does, and returns the result:
/// status 127 for a missing file and 126 otherwise, which ends a shell that is not
/// interactive.
fn failed_to_start<SE: brush_core::ShellExtensions>(
    context: &brush_core::ExecutionContext<'_, SE>,
    program: &std::path::Path,
    err: &std::io::Error,
) -> Result<ExecutionResult, brush_core::Error> {
    let missing = err.kind() == std::io::ErrorKind::NotFound;
    let reason = if missing {
        "No such file or directory"
    } else if program.is_dir() {
        "Is a directory"
    } else {
        "Permission denied"
    };
    writeln!(
        context.stderr(),
        "{}{}: {reason}",
        context.error_prolog(),
        program.display()
    )?;
    let mut result = ExecutionResult::new(if missing { 127 } else { 126 });
    if !context.shell.options().interactive {
        result.next_control_flow = ExecutionControlFlow::ExitShell;
    }
    Ok(result)
}

impl<SE: brush_core::ShellExtensions> builtins::Builtin<SE> for ExecCommand {
    type Error = brush_core::Error;

    async fn execute(
        self,
        context: brush_core::ExecutionContext<'_, SE>,
    ) -> Result<ExecutionResult, Self::Error> {
        if self.args.is_empty() {
            // When no arguments are present, then there's nothing for us to execute -- but we need
            // to ensure that any redirections setup for this builtin get applied to the calling
            // shell instance.
            #[allow(clippy::needless_collect)]
            let fds: Vec<_> = context.iter_fds().collect();

            context.shell.replace_open_files(fds.into_iter());
            return Ok(ExecutionResult::success());
        }

        // bash tries a name it finds no program for as a path, and names a directory there.
        if context
            .shell
            .resolve_external_command(&self.args[0])
            .is_none()
            && context.shell.absolute_path(&self.args[0]).is_dir()
        {
            writeln!(
                context.stderr(),
                "{}{}: {}: cannot execute: Is a directory",
                context.error_prolog(),
                context.command_name,
                self.args[0]
            )?;
            let mut result = ExecutionResult::from(ExecutionExitCode::CannotExecute);
            if context.shell.is_subshell() || !context.shell.options().interactive {
                result.next_control_flow = ExecutionControlFlow::ExitShell;
            }
            return Ok(result);
        }

        // If we know we're already running in a subshell, then `exec`ing is actually
        // unsafe, since it would also replace the *parent* shell instance. We instead
        // delegate to the `command` builtin to perform the execution, with an expectation
        // of returning.
        let has_options =
            self.empty_environment || self.exec_as_login || self.name_for_argv0.is_some();
        // With a guard the program is started and waited for below, which leaves the
        // parent shell alone. Without one, the options are not supported in a subshell.
        let starts_program = has_options && context.shell.execution_guard().is_some();
        if context.shell.is_subshell() && !starts_program {
            if has_options {
                return brush_core::error::unimp("exec with options in subshell not yet supported");
            }

            let cmd_cmd = crate::command::CommandCommand {
                command_and_args: self.args.clone(),
                ..Default::default()
            };

            // The command stands for the subshell from here on, so the subshell ends with it.
            let mut result = cmd_cmd.execute(context).await?;
            result.next_control_flow = ExecutionControlFlow::ExitShell;
            return Ok(result);
        }

        let mut argv0 = Cow::Borrowed(self.name_for_argv0.as_ref().unwrap_or(&self.args[0]));

        if self.exec_as_login {
            argv0 = Cow::Owned(std::format!("-{argv0}"));
        }

        // Resolve the program as running it as a command would.
        let Some(program) = context.shell.resolve_external_command(&self.args[0]) else {
            // As in bash, a shell that is not interactive exits when `exec` finds no command.
            writeln!(
                context.stderr(),
                "{}{}: {}: not found",
                context.error_prolog(),
                context.command_name,
                self.args[0]
            )?;
            let mut result = ExecutionResult::from(ExecutionExitCode::NotFound);
            if !context.shell.options().interactive {
                result.next_control_flow = ExecutionControlFlow::ExitShell;
            }
            return Ok(result);
        };

        let mut request = commands::compose_launch_request(
            &context,
            &program,
            argv0.as_str(),
            &self.args[1..],
            if self.empty_environment {
                commands::ProgramEnvironment::Empty
            } else {
                commands::ProgramEnvironment::Exported
            },
        );

        if let Some(guard) = context.shell.execution_guard().cloned() {
            if matches!(
                request.process_group,
                brush_core::processes::ProcessGroup::Inherit
            ) {
                request.process_group = brush_core::processes::ProcessGroup::New {
                    take_foreground: false,
                };
            }
            let env_map: std::collections::BTreeMap<String, String> = request
                .env
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            let plan = guard
                .prepare_exec(
                    &request.working_dir,
                    &request.program,
                    &request.argv0,
                    &request.args,
                    &env_map,
                    context.shell.depth() as u32,
                    context.shell.nested_eval_depth() > 0,
                )
                .map_err(brush_core::Error::from)?;
            match plan {
                brush_core::guard::GuardExecPlan::External {
                    command: cmd,
                    trace_seq,
                } => {
                    let child = match brush_core::sys::process::spawn_precomposed_command(
                        cmd,
                        request.open_files,
                        request.process_group,
                        request.kill_on_drop,
                        request.ignored_signals,
                    ) {
                        Ok(c) => c,
                        Err(err) => {
                            let failed = failed_to_start(&context, &program, &err)?;
                            guard.record_exec_completed(
                                trace_seq,
                                u8::from(failed.exit_code),
                                0,
                                None,
                            );
                            return Ok(failed);
                        }
                    };
                    if let Some(pgid) = child.pgid() {
                        guard.track_child_pgid(pgid);
                    }
                    let child = child.with_completion_hook(guard, trace_seq);
                    let mut res: ExecutionResult =
                        brush_core::ExecutionSpawnResult::StartedProcess(child)
                            .wait()
                            .await?
                            .into();
                    res.next_control_flow = brush_core::ExecutionControlFlow::ExitShell;
                    // The command stands for the shell: a signal that killed it ends the
                    // shell the same way.
                    if let Some(killed) = res.killed_by.take() {
                        context
                            .shell
                            .hold_killed_command(brush_core::KilledCommand {
                                killed: *killed,
                                command: String::new(),
                                source_name: String::new(),
                                line: None,
                                replaced_shell: true,
                            });
                    }
                    return Ok(res);
                }
                brush_core::guard::GuardExecPlan::NestedShell {
                    trace_seq,
                    argv,
                    cwd,
                    env,
                } => {
                    use std::io::{Read, Write};
                    let started = std::time::Instant::now();
                    let mut stdin_bytes = Vec::new();
                    if let Some(mut stdin_file) =
                        context.try_fd(brush_core::openfiles::OpenFiles::STDIN_FD)
                    {
                        if !stdin_file.is_terminal() {
                            let _ = stdin_file.read_to_end(&mut stdin_bytes);
                        }
                    }
                    let job = context.shell.background_job();
                    match guard.run_nested_shell(&argv, &cwd, &env, stdin_bytes, job) {
                        Ok(nested) => {
                            let duration_us =
                                u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
                            guard.record_exec_completed(
                                trace_seq,
                                nested.exit_code,
                                duration_us,
                                None,
                            );
                            if !nested.stdout.is_empty() {
                                let _ = context.stdout().write_all(&nested.stdout);
                            }
                            if !nested.stderr.is_empty() {
                                let _ = context.stderr().write_all(&nested.stderr);
                            }
                            let mut res = ExecutionResult::new(nested.exit_code);
                            res.next_control_flow = brush_core::ExecutionControlFlow::ExitShell;
                            // The nested shell stands for this one: a signal that ended
                            // it ends this shell the same way.
                            if let Some(signal) = nested.killed_by_signal {
                                context
                                    .shell
                                    .hold_killed_command(brush_core::KilledCommand {
                                        killed: brush_core::KilledBy {
                                            signal,
                                            core_dumped: false,
                                            pid: None,
                                        },
                                        command: String::new(),
                                        source_name: String::new(),
                                        line: None,
                                        replaced_shell: true,
                                    });
                            }
                            return Ok(res);
                        }
                        Err(err) => {
                            let duration_us =
                                u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
                            let code = match err {
                                brush_core::guard::GuardError::DenyAbort(_) => 125,
                                brush_core::guard::GuardError::DenyCommand(_) => 126,
                                brush_core::guard::GuardError::Io(_) => 1,
                            };
                            guard.record_exec_completed(trace_seq, code, duration_us, None);
                            return Err(brush_core::Error::from(err));
                        }
                    }
                }
            }
        }

        let exec_error = context.shell.process_launcher().exec(request);
        failed_to_start(&context, &program, &exec_error)
    }
}
