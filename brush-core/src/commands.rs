//! Command execution

use std::{
    borrow::Cow,
    fmt::{Display, Write as _},
    path::{Path, PathBuf},
};

use brush_parser::ast;

use crate::{
    ErrorKind, ExecutionControlFlow, ExecutionExitCode, ExecutionParameters, ExecutionResult,
    Shell, ShellFd, builtins, commands, env, error, escape,
    extensions::{self, ProcessLauncher as _, ShellExtensions, TaskSpawner as _},
    functions,
    interp::{self, Execute, ProcessGroupPolicy},
    openfiles::{self, OpenFiles},
    pathsearch, processes,
    results::ExecutionSpawnResult,
    sys, trace_categories, traps, variables,
};

/// Encapsulates the result of waiting for a command to complete.
pub enum CommandWaitResult {
    /// The command completed.
    CommandCompleted(ExecutionResult),
    /// The command was stopped before it completed.
    CommandStopped(ExecutionResult, processes::ChildProcess),
}

/// Represents the context for executing a command.
pub struct ExecutionContext<'a, SE: ShellExtensions = extensions::DefaultShellExtensions> {
    /// The shell in which the command is being executed.
    pub shell: &'a mut Shell<SE>,
    /// The name of the command being executed.
    pub command_name: String,
    /// The parameters for the execution.
    pub params: ExecutionParameters,
}

impl<'a, SE: ShellExtensions> ExecutionContext<'a, SE> {
    /// Returns a context for running `command_name` in `shell` with `params`;
    /// e.g., to run a builtin directly, outside of a script.
    ///
    /// # Arguments
    ///
    /// * `shell` - The shell to run the command in.
    /// * `command_name` - The name the command is invoked under.
    /// * `params` - The parameters to run it with.
    pub const fn new(
        shell: &'a mut Shell<SE>,
        command_name: String,
        params: ExecutionParameters,
    ) -> Self {
        Self {
            shell,
            command_name,
            params,
        }
    }
}

impl<SE: ShellExtensions> ExecutionContext<'_, SE> {
    /// Returns the builtin's state of type `S`, seeded with `S::default()` the
    /// first time it's asked for. The state is kept in the shell, keyed by its
    /// type alone, and cloned with the shell: a change made in a subshell
    /// stays there, as a change to a variable does.
    ///
    /// The type is the state's identity, so give each state a type of its own
    /// (a newtype, not a bare `usize`): a builtin registered under several
    /// names keeps one state, and builtins that share a state type share the
    /// state. Builtin state is kept out of a serialized shell (with the `serde`
    /// feature), so a shell restored from one starts each state afresh.
    pub fn state_mut<S: Clone + Default + Send + Sync + 'static>(&mut self) -> &mut S {
        self.shell.builtin_states_mut().get_mut_or_default()
    }

    /// Returns the standard input file; usable with `write!` et al.
    pub fn stdin(&self) -> impl std::io::Read + 'static {
        self.params.stdin(self.shell)
    }

    /// Returns the standard output file; usable with `write!` et al.
    pub fn stdout(&self) -> impl std::io::Write + 'static {
        self.params.stdout(self.shell)
    }

    /// Returns the standard error file; usable with `write!` et al.
    pub fn stderr(&self) -> impl std::io::Write + 'static {
        self.params.stderr(self.shell)
    }

    /// Returns the text that goes before an error message the command writes
    /// itself to the standard error file.
    pub fn error_prolog(&self) -> String {
        self.shell.error_prolog()
    }

    /// Returns the file descriptor with the given number. Returns `None`
    /// if the file descriptor is not open.
    ///
    /// # Arguments
    ///
    /// * `fd` - The file descriptor number to retrieve.
    pub fn try_fd(&self, fd: ShellFd) -> Option<openfiles::OpenFile> {
        self.params.try_fd(self.shell, fd)
    }

    /// Iterates over all open file descriptors.
    pub fn iter_fds(&self) -> impl Iterator<Item = (ShellFd, openfiles::OpenFile)> {
        self.params.iter_fds(self.shell)
    }
}

/// An argument to a command.
#[derive(Clone, Debug)]
pub enum CommandArg {
    /// A simple string argument.
    String(String),
    /// An assignment/declaration; typically treated as a string, but will
    /// be specially handled by a limited set of built-in commands.
    Assignment(ast::Assignment),
}

impl Display for CommandArg {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::String(s) => f.write_str(s),
            Self::Assignment(a) => write!(f, "{a}"),
        }
    }
}

impl From<String> for CommandArg {
    fn from(s: String) -> Self {
        Self::String(s)
    }
}

impl From<&String> for CommandArg {
    fn from(value: &String) -> Self {
        Self::String(value.clone())
    }
}

impl From<&str> for CommandArg {
    fn from(value: &str) -> Self {
        Self::String(value.to_owned())
    }
}

impl From<CommandArg> for String {
    /// Converts the argument to a string; an assignment renders as it was
    /// written. Like [`ToString::to_string`], but takes ownership instead of
    /// copying.
    fn from(value: CommandArg) -> Self {
        match value {
            CommandArg::String(s) => s,
            CommandArg::Assignment(a) => a.to_string(),
        }
    }
}

impl CommandArg {
    const fn to_string_len_hint(&self) -> usize {
        match self {
            Self::String(s) => s.len(),
            Self::Assignment(_) => 0,
        }
    }

    pub(crate) fn quote_for_tracing(&self) -> Cow<'_, str> {
        match self {
            Self::String(s) => escape::quote_if_needed(s, escape::QuoteMode::SingleQuote),
            Self::Assignment(a) => {
                let mut s = a.name.to_string();
                let op = if a.append { "+=" } else { "=" };
                s.push_str(op);
                s.push_str(&escape::quote_if_needed(
                    a.value.to_string().as_str(),
                    escape::QuoteMode::SingleQuote,
                ));
                s.into()
            }
        }
    }
}

/// Encapsulates a possibly-owned reference to a `Shell` for command execution.
pub enum ShellForCommand<'a, SE: extensions::ShellExtensions> {
    /// The command is run in the same shell as its parent; the provided
    /// mutable reference allows modifying the parent shell.
    ParentShell(&'a mut Shell<SE>),
    /// The command is run in its own owned shell (which is also provided).
    OwnedShell {
        /// The owned shell.
        target: Box<Shell<SE>>,
        /// The parent shell.
        parent: &'a mut Shell<SE>,
    },
}

impl<SE: extensions::ShellExtensions> std::ops::Deref for ShellForCommand<'_, SE> {
    type Target = Shell<SE>;

    fn deref(&self) -> &Self::Target {
        match self {
            ShellForCommand::ParentShell(shell) => shell,
            ShellForCommand::OwnedShell { target, .. } => target,
        }
    }
}

impl<SE: extensions::ShellExtensions> std::ops::DerefMut for ShellForCommand<'_, SE> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        match self {
            ShellForCommand::ParentShell(shell) => shell,
            ShellForCommand::OwnedShell { target, .. } => target,
        }
    }
}

/// The environment to start an external program with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProgramEnvironment {
    /// No variables at all (as for `exec -c`).
    Empty,
    /// The shell's exported variables and functions, as they are (as for `exec`).
    Exported,
    /// The shell's exported variables and functions, with `_` set to the program's
    /// path, as for a command the shell runs.
    Command,
}

/// Composes the [`processes::LaunchRequest`] for the process that runs the given
/// external command.
///
/// The process gets the shell's working directory and the context's open files,
/// and runs in the shell's process group; callers may change that.
///
/// # Arguments
///
/// * `context` - The execution context in which the command is being composed.
/// * `program` - The resolved path of the program to execute.
/// * `argv0` - The value to use for `argv[0]` (may be different from the command).
/// * `args` - The arguments to pass to the command.
/// * `env` - The environment to start the program with.
pub fn compose_launch_request<S: AsRef<str>, SE: extensions::ShellExtensions>(
    context: &ExecutionContext<'_, SE>,
    program: &Path,
    argv0: &str,
    args: &[S],
    env: ProgramEnvironment,
) -> processes::LaunchRequest {
    processes::LaunchRequest {
        program: program.to_owned(),
        argv0: argv0.to_owned(),
        args: args.iter().map(|arg| arg.as_ref().to_owned()).collect(),
        env: match env {
            ProgramEnvironment::Empty => vec![],
            ProgramEnvironment::Exported => compose_env(context.shell, None),
            ProgramEnvironment::Command => {
                compose_env(context.shell, Some(&program.to_string_lossy()))
            }
        },
        working_dir: context.shell.reachable_working_dir().into_owned(),
        open_files: context.iter_fds().into(),
        process_group: processes::ProcessGroup::Inherit,
        kill_on_drop: context.shell.options().kill_external_commands_on_drop,
        ignored_signals: context.shell.traps().ignored_signal_numbers(),
    }
}

/// Composes the environment for an external command: the shell's exported
/// variables and functions.
///
/// # Arguments
///
/// * `shell` - The shell whose exported state should be used.
/// * `program` - The program's path, to set `_` to, if it's to be set.
fn compose_env(
    shell: &Shell<impl extensions::ShellExtensions>,
    program: Option<&str>,
) -> Vec<(String, String)> {
    let mut env = vec![];

    // Add in exported variables, but `_`, if it's to be set below.
    for (k, v) in shell.env().iter_exported() {
        // NOTE: To match bash behavior, we only include exported variables
        // that are set and are not arrays. Arrays retain their export attribute
        // in the shell but are not serialized into a child process's environment.
        if (program.is_none() || k != "_")
            && let variables::ShellValue::String(value) = v.resolve_value(shell)
        {
            env.push((k.clone(), value));
        }
    }

    if let Some(program) = program {
        env.push(("_".to_owned(), program.to_owned()));
    }

    // Add in exported functions.
    for (func_name, registration) in shell.funcs().iter() {
        if registration.is_exported() {
            let var_name = std::format!("BASH_FUNC_{func_name}%%");
            let value = std::format!("() {}", registration.definition().body);
            env.push((var_name, value));
        }
    }

    env
}

pub(crate) async fn on_preexecute(
    cmd: &mut commands::SimpleCommand<'_, impl extensions::ShellExtensions>,
) -> Result<(), error::Error> {
    // Set BASH_COMMAND before invoking the DEBUG trap (and generally before
    // executing commands).
    let full_cmd = format_command_args(&cmd.args);
    cmd.shell.env_mut().update_or_add(
        "BASH_COMMAND",
        variables::ShellValueLiteral::Scalar(full_cmd),
        |_| Ok(()),
        env::EnvironmentLookup::Anywhere,
        env::EnvironmentScope::Global,
    )?;

    // Fire the DEBUG trap if one is registered.
    if cmd.shell.traps().handles(traps::TrapSignal::Debug) {
        let _ = cmd
            .shell
            .invoke_trap_handler(traps::TrapSignal::Debug, &cmd.params)
            .await?;
    }

    Ok(())
}

fn format_command_args(args: &[CommandArg]) -> String {
    let capacity = args
        .iter()
        .map(CommandArg::to_string_len_hint)
        .sum::<usize>()
        + args.len().saturating_sub(1);
    let mut result = String::with_capacity(capacity);

    for (i, arg) in args.iter().enumerate() {
        if i > 0 {
            result.push(' ');
        }
        let _ = write!(result, "{arg}");
    }

    result
}

/// Represents a simple command to be executed.
pub struct SimpleCommand<'a, SE: extensions::ShellExtensions> {
    /// The shell to run the command in.
    shell: ShellForCommand<'a, SE>,

    /// The execution parameters for the command.
    pub params: ExecutionParameters,

    /// The name of the command to execute.
    pub command_name: String,

    /// The arguments to the command, including the command itself.
    pub args: Vec<CommandArg>,

    /// Whether to consider shell functions when looking up the command name.
    /// If true, shell functions will be checked; if false, they will be ignored.
    pub use_functions: bool,

    /// Optional list of directories to search for external commands. If left
    /// `None`, the default search logic will be used.
    pub path_dirs: Option<Vec<PathBuf>>,

    /// The process group ID to use for externally executed commands. This may be
    /// `None`, in which case the default behavior will be used.
    pub process_group_id: Option<i32>,

    /// Optional override for the `argv[0]` value presented to an externally
    /// spawned process. When `None`, `command_name` is used.
    pub argv0: Option<String>,
}

impl<'a, SE: extensions::ShellExtensions> SimpleCommand<'a, SE> {
    /// Creates a new `SimpleCommand` instance.
    ///
    /// # Arguments
    ///
    /// * `shell` - The shell in which to execute the command.
    /// * `params` - The execution parameters for the command.
    /// * `command_name` - The name of the command to execute.
    /// * `args` - The arguments to the command, including the command itself.
    pub fn new<I>(
        shell: ShellForCommand<'a, SE>,
        params: ExecutionParameters,
        command_name: String,
        args: I,
    ) -> Self
    where
        I: IntoIterator<Item = CommandArg>,
    {
        Self {
            shell,
            params,
            command_name,
            args: args.into_iter().collect(),
            use_functions: true,
            path_dirs: None,
            process_group_id: None,
            argv0: None,
        }
    }

    /// Executes the simple command.
    ///
    /// The command may be a builtin, a shell function, or an externally
    /// executed command. This function's implementation is responsible for
    /// dispatching it appropriately according to the context provided.
    #[allow(
        clippy::missing_panics_doc,
        reason = "these unwrap calls should not panic"
    )]
    pub async fn execute(mut self) -> Result<ExecutionSpawnResult, error::Error> {
        if self.shell.is_policy_aborted() {
            return Err(error::Error::from(error::ErrorKind::PolicyAborted(
                "shell already aborted by prior DenyAbort".to_owned(),
            ))
            .into_fatal());
        }

        // First see if it's the name of a builtin.
        let builtin = self.shell.builtins().get(&self.command_name).cloned();

        // If we're in POSIX mode and found a special builtin (that's not disabled), then invoke it
        // without considering functions.
        if self.shell.options().posix_mode
            && builtin
                .as_ref()
                .is_some_and(|r| r.is_enabled() && r.is_special())
        {
            #[allow(clippy::unwrap_used, reason = "we just checked that builtin is Some")]
            let builtin = builtin.unwrap();
            return self.execute_via_builtin(builtin).await;
        }

        // Assuming we weren't requested not to do so, check if it's the name of
        // a shell function.
        if self.use_functions {
            if let Some(func_registration) =
                self.shell.funcs().get(self.command_name.as_str()).cloned()
            {
                return self.execute_via_function(func_registration).await;
            }
        }

        // If we haven't yet resolved the command name and found a builtin that's not disabled,
        // then invoke it.
        if let Some(builtin) = builtin {
            if builtin.is_enabled() {
                return self.execute_via_builtin(builtin).await;
            }
        }

        // We still haven't found a command to invoke. We'll need to look for an external command.
        // If we were given path directories to search, look through them for a match.
        // Otherwise, use our default search logic.
        let path = match &self.path_dirs {
            Some(path_dirs) if !sys::fs::contains_path_separator(&self.command_name) => {
                pathsearch::resolve_command(path_dirs, self.command_name.as_str())
            }
            _ => self.shell.resolve_external_command(&self.command_name),
        };

        // bash forks here, and its child reports a program that isn't there.
        Box::pin(self.shell.start_order().yield_to_started()).await;

        if let Some(path) = path {
            self.execute_via_external(&path)
        } else {
            // Bash updates $_ even when the command is not found, so mirror
            // that here before reporting the error.
            let last_arg = Self::take_last_arg(&self.args);
            self.shell.update_last_arg_variable(last_arg);

            Err(ErrorKind::CommandNotFound(self.command_name).into())
        }
    }

    /// Extracts the owned string representation of the last argument of a
    /// command, suitable for recording into `$_`.
    fn take_last_arg(args: &[CommandArg]) -> Option<String> {
        args.last().map(ToString::to_string)
    }

    async fn execute_via_builtin(
        self,
        builtin: builtins::Registration<SE>,
    ) -> Result<ExecutionSpawnResult, error::Error> {
        match self.shell {
            ShellForCommand::OwnedShell { target, .. } => {
                Ok(Self::execute_via_builtin_in_owned_shell(
                    *target,
                    self.params,
                    builtin,
                    self.command_name,
                    self.args,
                )
                .await)
            }
            ShellForCommand::ParentShell(..) => {
                self.execute_via_builtin_in_parent_shell(builtin).await
            }
        }
    }

    // Not an `async fn`: its future would hold `shell`, and that would grow the
    // future of every simple command, not just this rare case.
    fn execute_via_builtin_in_owned_shell(
        mut shell: Shell<SE>,
        params: ExecutionParameters,
        builtin: builtins::Registration<SE>,
        command_name: String,
        args: Vec<CommandArg>,
    ) -> impl Future<Output = ExecutionSpawnResult> + use<SE> {
        let last_arg = Self::take_last_arg(&args);
        // Authorize non-last pipeline builtins synchronously BEFORE spawning the
        // blocking task so a `DenyAbort` latches before later pipeline stages launch.
        if let Some(guard) = shell.execution_guard().cloned() {
            let str_args: Vec<String> = args.iter().map(ToString::to_string).collect();
            let defer_to_source_open =
                matches!(command_name.as_str(), "source" | ".") && str_args.len() >= 2;
            if !defer_to_source_open {
                if let Err(err) = guard.authorize_builtin(
                    shell.working_dir(),
                    &command_name,
                    &str_args,
                    shell.depth() as u32,
                    shell.nested_eval_depth() > 0,
                ) {
                    let stderr = params.try_stderr(&shell);
                    let e = error::Error::from(err);
                    let result = shell.end_subshell(Err(e), || stderr);
                    shell.update_last_arg_variable(last_arg);
                    return futures::future::Either::Left(std::future::ready(
                        ExecutionSpawnResult::Completed(result),
                    ));
                }
            }
        }

        // Builtins may block (e.g., reading input), so keep them from holding up the
        // rest of the pipeline.
        let spawner = shell.task_spawner().clone();
        let task = spawner.spawn_blocking(async move {
            // The stage runs in a shell of its own, as a subshell does, so an
            // error ends the stage alone: it's reported on the stage's
            // standard error and becomes the stage's status.
            let stderr = params.try_stderr(&shell);
            let is_nested_eval_builtin = matches!(
                command_name.as_str(),
                "eval" | "trap" | "fc" | "source" | "."
            );
            let cmd_context = ExecutionContext::new(&mut shell, command_name, params);

            if is_nested_eval_builtin {
                cmd_context.shell.enter_nested_eval();
            }
            let result = execute_builtin_command(&builtin, cmd_context, args).await;
            if is_nested_eval_builtin {
                shell.exit_nested_eval();
            }
            let result = shell.end_subshell(result, || stderr);

            // Update $_ after command execution.
            shell.update_last_arg_variable(last_arg);

            Ok(result)
        });

        futures::future::Either::Right(async move { ExecutionSpawnResult::StartedTask(task.await) })
    }

    async fn execute_via_builtin_in_parent_shell(
        self,
        builtin: builtins::Registration<SE>,
    ) -> Result<ExecutionSpawnResult, error::Error> {
        let mut shell = self.shell;
        let last_arg = Self::take_last_arg(&self.args);

        let is_nested_eval_builtin = matches!(
            self.command_name.as_str(),
            "eval" | "trap" | "fc" | "source" | "."
        );
        // Gate every builtin through ashen's reference monitor before execution.
        // Note: `source`/`.` with a path argument is gated in `open_source_file`
        // with the resolved `source_path`; gate 0-arg `source`/`.` and all other
        // builtins right here.
        if let Some(guard) = shell.execution_guard().cloned() {
            let str_args: Vec<String> = self.args.iter().map(ToString::to_string).collect();
            let defer_to_source_open =
                matches!(self.command_name.as_str(), "source" | ".") && str_args.len() >= 2;
            if !defer_to_source_open {
                guard
                    .authorize_builtin(
                        shell.working_dir(),
                        &self.command_name,
                        &str_args,
                        shell.depth() as u32,
                        shell.nested_eval_depth() > 0,
                    )
                    .map_err(error::Error::from)?;
            }
        }

        let cmd_context = ExecutionContext::new(&mut shell, self.command_name, self.params);

        if is_nested_eval_builtin {
            cmd_context.shell.enter_nested_eval();
        }
        let result = execute_builtin_command(&builtin, cmd_context, self.args).await;
        if is_nested_eval_builtin {
            shell.exit_nested_eval();
        }

        // Update $_ after command execution.
        shell.update_last_arg_variable(last_arg);

        let result = result?;

        Ok(result.into())
    }

    async fn execute_via_function(
        self,
        func_registration: functions::Registration,
    ) -> Result<ExecutionSpawnResult, error::Error> {
        match self.shell {
            ShellForCommand::OwnedShell { target, .. } => {
                Ok(Self::execute_via_function_in_owned_shell(
                    *target,
                    self.params,
                    func_registration,
                    self.command_name,
                    self.args,
                )
                .await)
            }
            ShellForCommand::ParentShell(..) => {
                self.execute_via_function_in_parent_shell(func_registration)
                    .await
            }
        }
    }

    // As a non-last pipeline stage, a function must run as a background task
    // (mirroring `execute_via_builtin_in_owned_shell` above) rather than
    // being awaited inline in `spawn_pipeline_processes`'s own per-stage
    // loop: awaiting it inline there blocks that loop until the function's
    // body fully returns, so the *next* pipeline stage (the one that would
    // actually drain this function's stdout pipe) is never even spawned
    // until this one is done. A function that writes more to its stdout
    // pipe than the OS pipe buffer holds (~64KiB on Linux) before returning
    // then blocks on that `write()` forever, since nothing is reading the
    // other end yet -- a plain deadlock, not a slow completion. Confirmed
    // empirically with a two-line repro having nothing to do with any
    // external command or builtin: `f() { for i in $(seq 1 5000); do echo
    // line $i; done; }; f | cat` hangs indefinitely. Real bash always runs
    // every pipeline stage as its own concurrently-running process, so this
    // case never arises there.
    fn execute_via_function_in_owned_shell(
        mut shell: Shell<SE>,
        params: ExecutionParameters,
        func_registration: functions::Registration,
        command_name: String,
        args: Vec<CommandArg>,
    ) -> impl Future<Output = ExecutionSpawnResult> + use<SE> {
        let last_arg = Self::take_last_arg(&args);
        let spawner = shell.task_spawner().clone();
        let task = spawner.spawn_blocking(async move {
            // The stage runs in a shell of its own, as a subshell does, so an
            // error ends the stage alone.
            let stderr = params.try_stderr(&shell);
            let cmd_context = ExecutionContext::new(&mut shell, command_name, params);

            let spawn_result =
                invoke_shell_function(func_registration, cmd_context, &args[1..]).await;

            // Update $_ after command execution.
            shell.update_last_arg_variable(last_arg);

            let result = match spawn_result {
                Ok(ExecutionSpawnResult::Completed(result)) => Ok(result),
                Err(error) => Err(error),
                Ok(
                    ExecutionSpawnResult::StartedProcess(_) | ExecutionSpawnResult::StartedTask(_),
                ) => {
                    // invoke_shell_function() only ever returns Completed
                    // today; this guards against a silent behavior change
                    // rather than dropping already-started work.
                    return error::unimp(
                        "invoke_shell_function returned an unexpected spawn result",
                    );
                }
            };
            Ok(shell.end_subshell(result, || stderr))
        });

        async move { ExecutionSpawnResult::StartedTask(task.await) }
    }

    async fn execute_via_function_in_parent_shell(
        self,
        func_registration: functions::Registration,
    ) -> Result<ExecutionSpawnResult, error::Error> {
        let mut shell = self.shell;
        let last_arg = Self::take_last_arg(&self.args);

        let cmd_context = ExecutionContext::new(&mut shell, self.command_name, self.params);

        // Strip the function name off args.
        let result = invoke_shell_function(func_registration, cmd_context, &self.args[1..]).await;

        // $_ is reset *after* the function body runs, to the last argument of
        // the invocation (or the function name itself if zero args). Any
        // mutations made inside the body are overwritten — this matches bash,
        // where the caller observes only the invocation's last argument.
        shell.update_last_arg_variable(last_arg);

        result
    }

    fn execute_via_external(self, path: &Path) -> Result<ExecutionSpawnResult, error::Error> {
        let mut shell = self.shell;
        let last_arg = Self::take_last_arg(&self.args);

        let cmd_context = ExecutionContext::new(&mut shell, self.command_name, self.params);

        let result = execute_external_command(
            cmd_context,
            path,
            self.process_group_id,
            self.argv0.as_deref(),
            &self.args[1..],
        );

        // Update $_ after command execution.
        shell.update_last_arg_variable(last_arg);

        result
    }
}

/// Returns whether the program at `path`, as the command's shell sees it, can be started.
fn can_start(
    context: &ExecutionContext<'_, impl extensions::ShellExtensions>,
    path: &Path,
) -> bool {
    sys::fs::PathExt::executable(context.shell.working_dir().join(path).as_path())
}

pub(crate) fn execute_external_command(
    context: ExecutionContext<'_, impl extensions::ShellExtensions>,
    executable_path: &Path,
    process_group_id: Option<i32>,
    argv0_override: Option<&str>,
    args: &[CommandArg],
) -> Result<ExecutionSpawnResult, error::Error> {
    // Filter out the args; we only want strings.
    let cmd_args = args
        .iter()
        .filter_map(|e| {
            if let CommandArg::String(s) = e {
                Some(s)
            } else {
                None
            }
        })
        .collect::<Vec<_>>();

    // Before we lose ownership of the open files, figure out if stdin will be a terminal.
    let child_stdin_is_terminal = context
        .try_fd(openfiles::OpenFiles::STDIN_FD)
        .is_some_and(|f| f.is_terminal());

    // Figure out if we should be setting up a new process group.
    let new_pg = matches!(
        context.params.process_group_policy,
        ProcessGroupPolicy::NewProcessGroup
    );

    // argv[0] defaults to context.command_name (the user-facing name of the
    // command) unless the caller specified an explicit override.
    let argv0 = argv0_override.unwrap_or(context.command_name.as_str());

    let mut request = compose_launch_request(
        &context,
        executable_path,
        argv0,
        cmd_args.as_slice(),
        ProgramEnvironment::Command,
    );

    // Set up process group state.
    request.process_group = if new_pg {
        if child_stdin_is_terminal && context.shell.options().external_cmd_leads_session {
            processes::ProcessGroup::NewSession
        } else {
            processes::ProcessGroup::New {
                take_foreground: child_stdin_is_terminal,
            }
        }
    } else if let Some(pgid) = process_group_id {
        // We need to join an established process group.
        processes::ProcessGroup::Join(pgid)
    } else {
        processes::ProcessGroup::Inherit
    };

    // When tracing is enabled, report.
    tracing::debug!(
        target: trace_categories::COMMANDS,
        "Spawning: cmd='{} {}'",
        executable_path.display(),
        request.args.join(" ")
    );

    if let Some(guard) = context.shell.execution_guard().cloned() {
        // Under an active reference monitor, never spawn external children in the
        // parent shell's own process group so `DenyAbort` can cleanly signal all
        // active background and pipeline children without touching the host PGID.
        if matches!(request.process_group, processes::ProcessGroup::Inherit) {
            request.process_group = processes::ProcessGroup::New {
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
            .map_err(error::Error::from)?;
        // A stage of a pipeline starts no program while the stage before may yet stop the
        // pipeline.
        context.shell.start_order().cleared();
        if context.shell.is_policy_aborted() {
            return Err(crate::guard::GuardError::DenyAbort(
                "session aborted by policy".to_owned(),
            )
            .into());
        }
        // The program is allowed and about to start: the shells started before run by now.
        // One that cannot start fails at once, and says so before they go on.
        if can_start(&context, executable_path) {
            context.shell.release_started();
        }
        return match plan {
            crate::guard::GuardExecPlan::External {
                command: cmd,
                trace_seq,
            } => {
                match crate::sys::process::spawn_precomposed_command(
                    cmd,
                    request.open_files,
                    request.process_group,
                    request.kill_on_drop,
                    request.ignored_signals,
                ) {
                    Ok(child) => {
                        if let Some(pid) = child.pid() {
                            context.shell.record_started_process(pid);
                        }
                        if let Some(pgid) = child.pgid() {
                            guard.track_child_pgid(pgid);
                        }
                        let child = child.with_completion_hook(guard, trace_seq);
                        Ok(ExecutionSpawnResult::StartedProcess(child))
                    }
                    Err(spawn_err) => {
                        let exit_code = if spawn_err.kind() == std::io::ErrorKind::NotFound {
                            127
                        } else {
                            126
                        };
                        guard.record_exec_completed(trace_seq, exit_code, 0, None);
                        Err(spawn_error(context, spawn_err))
                    }
                }
            }
            crate::guard::GuardExecPlan::NestedShell {
                trace_seq,
                argv,
                cwd,
                env,
            } => {
                use std::io::{Read, Write};
                let started = std::time::Instant::now();
                let mut stdin_bytes = Vec::new();
                if let Some(mut stdin_file) = context.try_fd(openfiles::OpenFiles::STDIN_FD) {
                    if !stdin_file.is_terminal() {
                        let _ = stdin_file.read_to_end(&mut stdin_bytes);
                    }
                }
                let job = context.shell.background_job();
                let ran = guard.run_nested_shell(&argv, &cwd, &env, stdin_bytes, job);
                // The job's signals are this shell's again.
                context.shell.sync_background_job_traps();
                match ran {
                    Ok(nested) => {
                        let duration_us =
                            u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
                        guard.record_exec_completed(trace_seq, nested.exit_code, duration_us, None);
                        if !nested.stdout.is_empty() {
                            let _ = context.stdout().write_all(&nested.stdout);
                        }
                        if !nested.stderr.is_empty() {
                            let _ = context.stderr().write_all(&nested.stderr);
                        }
                        let mut result = ExecutionResult::new(nested.exit_code);
                        // The nested shell ran in this process, which stands for it.
                        result.killed_by = nested.killed_by_signal.map(|signal| {
                            Box::new(crate::results::KilledBy {
                                signal,
                                core_dumped: false,
                                pid: i32::try_from(sys::process::id()).ok(),
                            })
                        });
                        Ok(result.into())
                    }
                    Err(err) => {
                        let duration_us =
                            u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
                        let code = match err {
                            crate::guard::GuardError::DenyAbort(_) => 125,
                            crate::guard::GuardError::DenyCommand(_) => 126,
                            crate::guard::GuardError::Io(_) => 1,
                        };
                        guard.record_exec_completed(trace_seq, code, duration_us, None);
                        Err(error::Error::from(err))
                    }
                }
            }
        };
    }

    if can_start(&context, executable_path) {
        context.shell.release_started();
    }
    match context.shell.process_launcher().spawn(request) {
        Ok(child) => {
            if let Some(pid) = child.pid() {
                context.shell.record_started_process(pid);
            }
            Ok(ExecutionSpawnResult::StartedProcess(child))
        }
        Err(spawn_err) => {
            if context.shell.options().interactive {
                sys::terminal::move_self_to_foreground()?;
            }

            Err(spawn_error(context, spawn_err))
        }
    }
}

/// Translates an error from starting an external command into a shell error.
fn spawn_error(
    context: ExecutionContext<'_, impl extensions::ShellExtensions>,
    spawn_err: std::io::Error,
) -> error::Error {
    if spawn_err.kind() == std::io::ErrorKind::PermissionDenied
        && context
            .shell
            .absolute_path(std::path::Path::new(&context.command_name))
            .is_dir()
    {
        // As bash reports a directory named as a command.
        return error::ErrorKind::FailedToExecuteCommand(
            context.command_name,
            std::io::Error::new(std::io::ErrorKind::IsADirectory, "Is a directory"),
        )
        .into();
    }
    if spawn_err.kind() == std::io::ErrorKind::NotFound {
        if !context.shell.reachable_working_dir().exists() {
            error::ErrorKind::WorkingDirMissing(context.shell.working_dir().to_owned()).into()
        } else {
            error::ErrorKind::CommandNotFound(context.command_name).into()
        }
    } else {
        error::ErrorKind::FailedToExecuteCommand(context.command_name, spawn_err).into()
    }
}

async fn execute_builtin_command<SE: extensions::ShellExtensions>(
    builtin: &builtins::Registration<SE>,
    context: ExecutionContext<'_, SE>,
    args: Vec<CommandArg>,
) -> Result<ExecutionResult, error::Error> {
    // In POSIX mode, special builtins that return errors are to be treated as fatal.
    let mark_errors_fatal = builtin.is_special() && context.shell.options().posix_mode;

    match context.command_name.as_str() {
        // These read the process IDs of background jobs.
        "wait" | "jobs" | "kill" | "disown" | "fg" | "bg" => {
            // A job's shell that waits starts no program soon: what reads the job's
            // process ID, such as a `kill` for the job, need not wait for one.
            if context.command_name == "wait" {
                context.shell.settle_own_background_job();
            }
            context.shell.settle_background_pids().await;
        }
        // These may wait for input for as long as it takes.
        "read" | "mapfile" | "readarray" | "source" | "." => context.shell.release_started(),
        _ => {}
    }

    // Writing to a pipe that nothing reads sends bash `SIGPIPE`, which ends it unless the
    // script handles or ignores the signal.
    let sigpipe = traps::TrapSignal::Signal(sys::signal::Signal::SIGPIPE);
    // With the signal handled or ignored, the builtin fails and says so.
    let failed_write = context.shell.traps().handles(sigpipe).then(|| {
        let message = format!(
            "{}{}: write error: Broken pipe",
            context.error_prolog(),
            context.command_name
        );
        (context.stderr(), message)
    });

    match builtin.execute(context, args).await {
        Ok(result) => Ok(result),
        Err(e) => {
            if let Some(io_err) = e.as_io_error() {
                if io_err.kind() == std::io::ErrorKind::BrokenPipe {
                    if let Some((mut stderr, message)) = failed_write {
                        use std::io::Write as _;
                        let _ = writeln!(stderr, "{message}");
                        return Ok(ExecutionResult::general_error());
                    }
                    let mut result = ExecutionResult::from(ExecutionExitCode::from(io_err));
                    result.next_control_flow = ExecutionControlFlow::ExitShell;
                    result.killed_by = Some(Box::new(crate::results::KilledBy {
                        signal: sys::signal::Signal::SIGPIPE as i32,
                        core_dumped: false,
                        pid: None,
                    }));
                    return Ok(result);
                }
            }

            Err(if mark_errors_fatal { e.into_fatal() } else { e })
        }
    }
}

pub(crate) async fn invoke_shell_function(
    function: functions::Registration,
    mut context: ExecutionContext<'_, impl extensions::ShellExtensions>,
    args: &[CommandArg],
) -> Result<ExecutionSpawnResult, error::Error> {
    let ast::FunctionBody(body, redirects) = &function.definition().body;

    // Apply any redirects specified at function definition-time.
    if let Some(redirects) = redirects {
        for redirect in &redirects.0 {
            if let Err(e) =
                interp::setup_redirect(context.shell, &mut context.params, redirect).await
            {
                match e.kind() {
                    error::ErrorKind::PolicyAborted(_) => return Err(e),
                    error::ErrorKind::PolicyDenied(_) => {
                        let _ = context
                            .shell
                            .display_error(&mut context.params.stderr(context.shell), &e);
                        return Ok(ExecutionResult::new(126).into());
                    }
                    _ => return Err(e),
                }
            }
        }
    }

    let positional_args = args.iter().map(|a| a.to_string());

    // Enter the function; it's left however its body ends, even if it's cancelled.
    let mut shell =
        context
            .shell
            .enter_function(context.command_name.as_str(), &function, positional_args)?;

    // A function executes within the current shell process and shares its caller's open files,
    // so the parameters are passed through by shared reference rather than cloned. This prevents
    // direct mutation of the caller's `ExecutionParameters` open-file table, though the function
    // may still change the shell's persistent open files via builtins (e.g. `exec`).
    // A function does not inherit the `RETURN` trap unless `functrace` is on. A trap that the
    // function sets itself runs when the function returns, and stays set after it.
    let return_trap = crate::traps::TrapSignal::Return;
    let outer_return_trap = if shell
        .options()
        .shell_functions_inherit_debug_and_return_traps
    {
        None
    } else {
        shell.traps().get_handler(return_trap).cloned()
    };
    if outer_return_trap.is_some() {
        shell.traps_mut().remove_handlers(return_trap);
    }

    let result = body.execute(&mut shell, &context.params).await;

    if shell.traps().handles(return_trap) {
        if result.as_ref().is_ok_and(|r| !r.is_exit()) {
            Box::pin(shell.run_return_trap(&context.params)).await;
        }
    } else if let Some(handler) = outer_return_trap {
        shell
            .traps_mut()
            .register_handler(return_trap, handler.command, handler.source_info);
    }

    // Leave the function: pop its frame and its local variables.
    drop(shell);

    // Get the actual execution result from the body of the function.
    let mut result = result?;

    // Handle control-flow.
    match result.next_control_flow {
        ExecutionControlFlow::ReturnFromFunctionOrScript => {
            // It's now been handled.
            result.next_control_flow = ExecutionControlFlow::Normal;
        }
        _ => {}
    }

    Ok(result.into())
}

pub(crate) async fn invoke_command_in_subshell_and_get_output(
    shell: &mut Shell<impl extensions::ShellExtensions>,
    params: &ExecutionParameters,
    s: String,
) -> Result<String, error::Error> {
    // bash forks here, which gives the jobs started before a moment to run. The
    // substitution's shell lists them by their process IDs.
    shell.fork_with_settled_jobs().await;

    // Instantiate a subshell to run the command in.
    let mut subshell = shell.clone();
    subshell.enter_substitution();
    // The substitution's lines continue from the line of the command it is in.
    subshell.start_nested_lines(None);

    // Command substitutions don't inherit errexit by default. Only inherit it when
    // command_subst_inherits_errexit is enabled, otherwise disable errexit in the subshell.
    if !shell.options().command_subst_inherits_errexit {
        subshell.options_mut().exit_on_nonzero_command_exit = false;
    }

    // Get our own set of parameters we can customize and use.
    let mut params = params.clone();
    params.process_group_policy = ProcessGroupPolicy::SameProcessGroup;

    // Set up pipe so we can read the output.
    let (reader, writer) = sys::pipes::pipe()?;
    params.set_fd(OpenFiles::STDOUT_FD, writer.into());

    let mut async_reader = sys::async_pipe::AsyncPipeReader::new(reader)?;

    // The command may block writing to the pipe (e.g., a builtin writing more than the
    // pipe's buffer holds), so don't run it on a thread that drives the runtime's I/O:
    // that thread must stay free to deliver readiness to the reader below.
    let cmd_join_handle = shell
        .task_spawner()
        .spawn_blocking(run_substitution_command(subshell, params, s))
        .await;

    let output_str = async_reader.read_to_string().await?;

    // Now observe the command's completion.
    let run_result = cmd_join_handle.await?;
    let cmd_result = run_result?;

    // Store the status.
    shell.set_last_exit_status(cmd_result.exit_code.into());

    // Note: $_ is naturally isolated from the parent because we cloned the
    // shell to run the substitution.

    Ok(output_str)
}

async fn run_substitution_command(
    mut shell: Shell<impl extensions::ShellExtensions>,
    mut params: ExecutionParameters,
    command: String,
) -> Result<ExecutionResult, error::Error> {
    // Parse the string into a whole shell program.
    let command_text = command.clone();
    let parse_result = shell.parse_string(command);

    // Check for a command that is only an input redirection ("< file").
    // If detected, emulate `cat file` to stdout and return immediately.
    // If we failed to parse, then we'll fall below and handle it there.
    if let Ok(program) = &parse_result {
        if let Some(redir) = try_unwrap_bare_input_redir_program(program) {
            // A file that does not open fails the substitution, as it fails a command.
            if let Err(e) = interp::setup_redirect(&mut shell, &mut params, redir).await {
                let status = match e.kind() {
                    error::ErrorKind::PolicyAborted(_) => return Err(e),
                    error::ErrorKind::PolicyDenied(_) => ExecutionResult::new(126),
                    _ => ExecutionResult::general_error(),
                };
                let _ = shell.display_error(&mut params.stderr(&shell), &e);
                return Ok(status);
            }
            // bash gives nothing, and no error, for a file it opens and cannot read.
            let _ = std::io::copy(&mut params.stdin(&shell), &mut params.stdout(&shell));
            return Ok(ExecutionResult::new(0));
        }
    }

    // bash reports a substitution's syntax error under this name.
    let source_info = crate::SourceInfo::from("command substitution");

    // As bash does, show the line of an unexpected token after the error.
    let error_line = match &parse_result {
        Err(brush_parser::ParseError::ParsingNear(position, _)) => command_text
            .lines()
            .nth(position.line.saturating_sub(1))
            .map(|text| (position.line, text.to_owned())),
        _ => None,
    };

    // Handle the parse result using default shell behavior.
    let result = shell
        .run_parsed_result(parse_result, &source_info, &params)
        .await;
    if let Some((line, text)) = error_line {
        let source_line = error::Error::from(error::ErrorKind::SyntaxErrorSourceLineIn(
            source_info.source.clone(),
            line,
            text,
        ));
        let _ = shell.display_error(&mut params.stderr(&shell), &source_line);
    }
    shell.run_subshell_exit_trap(&params, result).await
}

// Detects a subshell command that consists solely of a single input redirection
// (e.g., "< file"), returning the IoRedirect when present.
fn try_unwrap_bare_input_redir_program(program: &ast::Program) -> Option<&ast::IoRedirect> {
    // We're looking for exactly one complete command...
    let [complete] = program.complete_commands.as_slice() else {
        return None;
    };

    // ...a single list item...
    let ast::CompoundList(items) = complete;
    let [item] = items.as_slice() else {
        return None;
    };

    // ...with a single pipeline (no && or || chaining)...
    let and_or = &item.0;
    if !and_or.additional.is_empty() {
        return None;
    }

    // ...not negated...
    let pipeline = &and_or.first;
    if pipeline.bang {
        return None;
    }

    // ...with a single command in the pipeline...
    let [ast::Command::Simple(simple_cmd)] = pipeline.seq.as_slice() else {
        return None;
    };

    // ...with no program word/name and no suffix...
    if simple_cmd.word_or_name.is_some() || simple_cmd.suffix.is_some() {
        return None;
    }

    // ...and exactly one prefix containing an I/O redirect...
    let prefix = simple_cmd.prefix.as_ref()?;
    let [ast::CommandPrefixOrSuffixItem::IoRedirect(redir)] = prefix.0.as_slice() else {
        return None;
    };

    // ...that is a file input redirection to a filename, targeting stdin.
    match redir {
        ast::IoRedirect::File(
            fd,
            ast::IoFileRedirectKind::Read,
            ast::IoFileRedirectTarget::Filename(..),
        ) if fd.is_none_or(|fd| fd == openfiles::OpenFiles::STDIN_FD) => Some(redir),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assignment(name: ast::AssignmentName, value: &str, append: bool) -> CommandArg {
        CommandArg::Assignment(ast::Assignment {
            name,
            value: ast::AssignmentValue::Scalar(ast::Word::new(value)),
            append,
            loc: crate::SourceSpan::default(),
        })
    }

    #[test]
    fn a_word_converts_to_itself() {
        assert_eq!(String::from(CommandArg::from("a b")), "a b");
        assert_eq!(String::from(CommandArg::from(&String::from("x"))), "x");
        assert_eq!(String::from(CommandArg::from(String::new())), "");
    }

    #[test]
    fn an_assignment_converts_to_its_text() {
        let name = || ast::AssignmentName::VariableName("x".to_owned());
        assert_eq!(String::from(assignment(name(), "1 2", false)), "x=1 2");
        assert_eq!(String::from(assignment(name(), "1", true)), "x+=1");
        assert_eq!(String::from(assignment(name(), "", false)), "x=");

        let element = ast::AssignmentName::ArrayElementName("a".to_owned(), "1".to_owned());
        assert_eq!(String::from(assignment(element, "v", false)), "a[1]=v");
    }

    #[test]
    fn conversion_matches_display() {
        let args = [
            CommandArg::from("w"),
            assignment(ast::AssignmentName::VariableName("x".to_owned()), "1", true),
        ];
        for arg in args {
            assert_eq!(arg.to_string(), String::from(arg));
        }
    }
}
