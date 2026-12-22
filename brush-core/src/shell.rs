//! Module defining the core shell structure and behavior.

use std::borrow::Cow;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use tokio::sync::Mutex;

use crate::{
    ExecutionControlFlow, ExecutionResult, builtins, env::ShellEnvironment, error, extensions,
    functions, interfaces, jobs, keywords, openfiles, options::RuntimeOptions, pathcache,
    wellknownvars,
};

/// Type for storing a key bindings helper.
pub type KeyBindingsHelper = Arc<Mutex<dyn interfaces::KeyBindings>>;

/// Type alias for shell file descriptors.
pub type ShellFd = i32;

// NOTE: The submodule files below (e.g., `shell/traps.rs`, `shell/callstack.rs`) contain
// `impl Shell<SE>` blocks that provide methods coordinating with types defined in the
// corresponding top-level modules (e.g., `traps.rs`, `callstack.rs`). This is an intentional
// layered architecture: top-level modules define domain types and data structures, while
// shell/ submodules implement Shell methods that operate on those types.

mod builder;
mod builtin_registry;
mod callstack;
mod completion;
mod env;
mod execution;
mod expansion;
mod fs;
mod funcs;
mod history;
mod initscripts;
mod io;
mod job_control;
mod parsing;
mod prompts;
mod readline;
mod state;
mod traps;

pub use builder::{CreateOptions, ShellBuilder, ShellBuilderState};
pub use initscripts::{ProfileLoadBehavior, RcLoadBehavior};
pub use state::ShellState;

/// Represents an instance of a shell.
///
/// # Type Parameters
///
/// * `SE` - The shell extensions implementation to use. These extensions are statically injected
///   into the shell at compile time to provide custom behavior. When unspecified, defaults to
///   `DefaultShellExtensions`, which provide standard behavior.
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Shell<SE: extensions::ShellExtensions = extensions::DefaultShellExtensions> {
    /// Injected error behavior.
    #[cfg_attr(feature = "serde", serde(skip, default = "default_error_formatter"))]
    error_formatter: SE::ErrorFormatter,

    /// Injected process launcher.
    #[cfg_attr(feature = "serde", serde(skip, default = "default_process_launcher"))]
    process_launcher: SE::ProcessLauncher,

    /// Injected task spawner.
    #[cfg_attr(feature = "serde", serde(skip, default = "default_task_spawner"))]
    task_spawner: SE::TaskSpawner,

    /// The builtins' state; see [`crate::ExecutionContext::state_mut`].
    #[cfg_attr(feature = "serde", serde(skip, default))]
    builtin_states: builtins::BuiltinStates,

    /// Trap handler configuration for the shell.
    traps: crate::traps::TrapHandlerConfig,

    /// Manages files opened and accessible via redirection operators.
    open_files: openfiles::OpenFiles,

    /// The current working directory.
    working_dir: PathBuf,

    /// The current working directory, held open, for when its path stops naming it.
    #[cfg_attr(feature = "serde", serde(skip))]
    working_dir_handle: Option<std::sync::Arc<std::fs::File>>,

    /// The shell environment, containing shell variables.
    env: ShellEnvironment,

    /// Shell function definitions.
    funcs: functions::FunctionEnv,

    /// Runtime shell options.
    options: RuntimeOptions,

    /// State of managed jobs.
    /// TODO(serde): Need to warn somehow that jobs cannot be serialized.
    #[cfg_attr(feature = "serde", serde(skip))]
    jobs: jobs::JobManager,

    /// Shell aliases.
    aliases: HashMap<String, String>,

    /// The status of the last completed command.
    last_exit_status: u8,

    /// Tracks changes to `last_exit_status`. Assignment-only commands observe it
    /// to tell whether an expansion set a status (see `interp.rs`), so code that
    /// rolls back `$?` must roll this back too.
    last_exit_status_change_count: usize,

    /// The status of each of the commands in the last pipeline.
    last_pipeline_statuses: Vec<u8>,

    /// Clone depth from the original ancestor shell.
    depth: usize,

    /// The number the `\#` prompt escape shows: 1, plus one for each command the
    /// interactive loop has run.
    command_number: usize,

    /// Shell name
    name: Option<String>,

    /// Positional shell arguments (not including shell name).
    args: Vec<String>,

    /// Shell version
    version: Option<String>,

    /// Detailed display string for the shell
    product_display_str: Option<String>,

    /// Function/script call stack.
    call_stack: crate::callstack::CallStack,

    /// Directory stack used by pushd et al.
    directory_stack: Vec<PathBuf>,

    /// Programmable completion state.
    completion: crate::completion::State,

    /// Shell built-in commands.
    #[cfg_attr(feature = "serde", serde(skip))]
    builtins: builtins::Registry<SE>,

    /// Shell program location cache.
    program_location_cache: pathcache::PathCache,

    /// Last "SECONDS" captured time.
    last_stopwatch_time: std::time::SystemTime,

    /// Last "SECONDS" offset requested.
    last_stopwatch_offset: u32,

    /// Parser implementation to use.
    #[cfg_attr(feature = "serde", serde(skip))]
    parser_impl: crate::parser::ParserImpl,

    /// Key bindings for the shell, optionally implemented by an interactive shell.
    #[cfg_attr(feature = "serde", serde(skip))]
    key_bindings: Option<KeyBindingsHelper>,

    /// History of commands executed in the shell.
    history: Option<crate::history::History>,

    /// Optional ashen execution-time reference monitor hook.
    #[cfg_attr(feature = "serde", serde(skip))]
    execution_guard: Option<Arc<dyn crate::guard::ExecutionGuard>>,

    /// Current nesting depth inside `eval`/`source`/`trap`/`fc`.
    #[cfg_attr(feature = "serde", serde(skip))]
    nested_eval_depth: u32,

    /// How many `for`, `while` and `until` loops this shell is running, one inside the other.
    #[cfg_attr(feature = "serde", serde(skip))]
    loop_depth: usize,

    /// How many compound commands this shell is running, one inside the other, since it
    /// started or was cloned.
    #[cfg_attr(feature = "serde", serde(skip))]
    compound_depth: usize,

    /// A command a signal killed that may be the last this shell runs: bash replaces
    /// itself with such a command, so it says nothing about it and ends as it ends.
    /// The next command the shell runs shows that it was not the last, and reports it.
    #[cfg_attr(feature = "serde", serde(skip))]
    held_killed_command: Option<crate::results::KilledCommand>,

    /// The background jobs and pipeline stages this shell started and still holds back.
    #[cfg_attr(feature = "serde", serde(skip))]
    start_order: crate::start_order::StartOrder,

    /// How many command and process substitutions this shell is nested in; `set -x`
    /// repeats the first character of `PS4` once for each.
    #[cfg_attr(feature = "serde", serde(skip))]
    substitution_depth: usize,

    /// Set in the shell of a background job: where it records the processes it starts.
    #[cfg_attr(feature = "serde", serde(skip))]
    own_background_pid: Option<jobs::BackgroundPid>,

    /// Whether this is the shell of that background job, and not a subshell inside it: the
    /// job's signals are for this shell's traps.
    #[cfg_attr(feature = "serde", serde(skip))]
    owns_background_job: bool,

    /// Whether that background job is one `( ... )` command, whose subshell is the job's
    /// shell in bash.
    #[cfg_attr(feature = "serde", serde(skip))]
    background_job_is_subshell: bool,

    /// The process ID of the last background job this shell started; the value of `$!`.
    #[cfg_attr(feature = "serde", serde(skip))]
    last_background_pid: Option<jobs::BackgroundPid>,

    /// The output process substitutions (`>(...)`) that still run, of this shell and of
    /// the shells cloned from it.
    #[cfg_attr(feature = "serde", serde(skip))]
    output_substitutions: jobs::RunningCount,

    /// The input process substitutions (`<(...)`) that still run, of this shell and of
    /// the shells cloned from it.
    #[cfg_attr(feature = "serde", serde(skip))]
    input_substitutions: jobs::RunningCount,
}

impl<SE: extensions::ShellExtensions> Clone for Shell<SE> {
    fn clone(&self) -> Self {
        Self {
            error_formatter: self.error_formatter.clone(),
            process_launcher: self.process_launcher.clone(),
            task_spawner: self.task_spawner.clone(),
            builtin_states: self.builtin_states.clone(),
            traps: self.traps.for_subshell(),
            open_files: self.open_files.clone(),
            working_dir: self.working_dir.clone(),
            working_dir_handle: self.working_dir_handle.clone(),
            env: self.env.clone(),
            funcs: self.funcs.clone(),
            options: self.options.clone(),
            jobs: self.jobs.for_subshell(),
            aliases: self.aliases.clone(),
            last_exit_status: self.last_exit_status,
            last_exit_status_change_count: self.last_exit_status_change_count,
            last_pipeline_statuses: self.last_pipeline_statuses.clone(),
            name: self.name.clone(),
            args: self.args.clone(),
            version: self.version.clone(),
            product_display_str: self.product_display_str.clone(),
            call_stack: {
                // Subshells must not inherit the parent's "currently handling signal X"
                // state; otherwise a trap handler that spawns a subshell would see itself
                // as already inside that handler and skip re-entrant delivery.
                let mut cs = self.call_stack.clone();
                cs.clear_active_trap_signals();
                cs
            },
            directory_stack: self.directory_stack.clone(),
            // A subshell of a completion function (e.g. `$(compgen ...)`) is in that
            // completion too. Like a forked subshell in bash, it changes only its own copy
            // (e.g. with `compopt`), which its parent doesn't see.
            completion: self.completion.clone(),
            builtins: self.builtins.clone(),
            program_location_cache: self.program_location_cache.clone(),
            last_stopwatch_time: self.last_stopwatch_time,
            last_stopwatch_offset: self.last_stopwatch_offset,
            parser_impl: self.parser_impl,
            key_bindings: self.key_bindings.clone(),
            history: self.history.clone(),
            execution_guard: self.execution_guard.clone(),
            nested_eval_depth: self.nested_eval_depth,
            loop_depth: self.loop_depth,
            // A shell of its own counts its own compound commands and last command.
            compound_depth: 0,
            held_killed_command: None,
            start_order: self.start_order.clone(),
            substitution_depth: self.substitution_depth,
            own_background_pid: self.own_background_pid.clone(),
            owns_background_job: false,
            background_job_is_subshell: false,
            last_background_pid: self.last_background_pid.clone(),
            output_substitutions: self.output_substitutions.clone(),
            input_substitutions: self.input_substitutions.clone(),
            depth: self.depth + 1,
            command_number: self.command_number,
        }
    }
}

impl<SE: extensions::ShellExtensions> AsRef<Self> for Shell<SE> {
    fn as_ref(&self) -> &Self {
        self
    }
}

impl<SE: extensions::ShellExtensions> AsMut<Self> for Shell<SE> {
    fn as_mut(&mut self) -> &mut Self {
        self
    }
}

impl<SE: extensions::ShellExtensions> Shell<SE> {
    /// Returns a new shell instance created with the given options.
    /// Does *not* load any configuration files (e.g., bashrc).
    ///
    /// # Arguments
    ///
    /// * `options` - The options to use when creating the shell.
    pub(crate) fn new(options: CreateOptions<SE>) -> Result<Self, error::Error> {
        // Compute runtime options before moving fields out of `options`.
        let runtime_options = RuntimeOptions::defaults_from(&options);

        let working_dir = options.working_dir.map_or_else(std::env::current_dir, Ok)?;

        // Instantiate the shell with some defaults.
        let mut shell = Self {
            error_formatter: options.error_formatter,
            process_launcher: options.process_launcher,
            task_spawner: options.task_spawner,
            builtin_states: builtins::BuiltinStates::default(),
            open_files: openfiles::OpenFiles::new(),
            options: runtime_options,
            name: options.shell_name,
            args: options.shell_args.unwrap_or_default(),
            version: options.shell_version,
            product_display_str: options.shell_product_display_str,
            working_dir_handle: fs::open_directory(&working_dir),
            working_dir,
            builtins: options.builtins,
            parser_impl: options.parser,
            key_bindings: options.key_bindings,
            ..Self::default()
        };

        // Add in any open files provided.
        shell.open_files.update_from(options.fds.into_iter());

        // TODO(patterns): Without this a script that sets extglob will fail because we
        // parse the entire script with the same settings.
        shell.options.extended_globbing = true;

        // If requested, seed parameters from environment.
        if !options.do_not_inherit_env {
            wellknownvars::inherit_env_vars(&mut shell)?;
        }

        // If requested, set well-known variables.
        if !options.skip_well_known_vars {
            wellknownvars::init_well_known_vars(&mut shell)?;
        }

        // Set any provided variables.
        for (var_name, var_value) in options.vars {
            shell.env.set_global(var_name, var_value)?;
        }

        // Set up history, if relevant. The history file itself is loaded later, once startup
        // files have run, since they may change HISTFILE.
        if shell.options.enable_command_history {
            shell.history = Some(crate::history::History::default());
        }

        Ok(shell)
    }
}

impl<SE: extensions::ShellExtensions> Shell<SE> {
    /// Increments the interactive line offset in the shell by the indicated number
    /// of lines. The interactive loop calls this once after each command it runs, so
    /// it also advances the command number that the `\#` prompt escape shows.
    ///
    /// # Arguments
    ///
    /// * `delta` - The number of lines to increment the current line offset by.
    pub fn increment_interactive_line_offset(&mut self, delta: usize) {
        self.call_stack.increment_current_line_offset(delta);
        // shortcut: counts every line the loop runs, which bash doesn't for blank, comment-only
        // or unparsable ones or for a bound key; count where the reader loop parses, once it's
        // in core.
        self.command_number += 1;
    }

    /// Updates the currently executing command in the shell.
    pub fn set_current_cmd(&mut self, cmd: &impl brush_parser::ast::Node) {
        self.call_stack
            .set_current_pos(cmd.location().map(|span| span.start));
    }

    /// Updates the currently executing command in the shell to `cmd`. Its line is
    /// the one bash reports: where a simple command's first word ends, which differs
    /// from where the command starts when that word spans lines.
    pub fn set_current_command(&mut self, cmd: &brush_parser::ast::Command) {
        use brush_parser::ast::SourceLocation as _;

        let mut position = cmd.location().map(|span| span.start);
        // Nested source counts its lines from where its first command starts.
        if let Some(start) = &position {
            self.call_stack.anchor_nested_lines(start.line);
        }
        if let brush_parser::ast::Command::Simple(simple) = cmd {
            let first_word = simple
                .prefix
                .as_ref()
                .and_then(|prefix| prefix.0.first())
                .and_then(|item| item.location())
                .or_else(|| {
                    simple
                        .word_or_name
                        .as_ref()
                        .and_then(|word| word.location())
                });
            if let (Some(start), Some(first_word)) = (&position, first_word)
                && first_word.end.line > start.line
            {
                let mut end_of_word = (**start).clone();
                end_of_word.line = first_word.end.line;
                position = Some(std::sync::Arc::new(end_of_word));
            }
        }
        self.call_stack.set_current_pos(position);
    }

    /// Moves the currently executing position in the shell to `line`, in the source
    /// it is already in.
    pub fn set_current_line(&mut self, line: usize) {
        let position = self
            .call_stack
            .current_frame()
            .and_then(|frame| frame.current.as_deref())
            .map_or_else(
                || crate::SourcePosition {
                    byte_offset: 0,
                    line,
                    column: 1,
                },
                |current| crate::SourcePosition {
                    line,
                    ..current.clone()
                },
            );
        self.call_stack
            .set_current_pos(Some(std::sync::Arc::new(position)));
    }

    /// Runs nested source's lines on from the line of the command that is running,
    /// until `restore_nested_lines` is given what this returns. `first` is the line
    /// of the nested source that stands on the command's line; `None` leaves it to
    /// the first command the nested source runs.
    pub fn start_nested_lines(
        &mut self,
        first: Option<usize>,
    ) -> Option<crate::callstack::NestedLines> {
        let outer = self
            .call_stack
            .current_frame()
            .and_then(crate::callstack::Frame::current_line)
            .unwrap_or(1);
        self.call_stack
            .replace_nested_lines(Some(crate::callstack::NestedLines { outer, first }))
    }

    /// Puts back how lines were numbered before `start_nested_lines`.
    pub fn restore_nested_lines(&mut self, previous: Option<crate::callstack::NestedLines>) {
        self.call_stack.replace_nested_lines(previous);
    }

    /// Updates the `$_` shell variable (last-argument of the previous simple
    /// command).
    ///
    /// Passes `Some(last_arg)` to record the last argument of the just-executed
    /// command, or `None` to clear `$_` (used for assignment-only statements,
    /// which bash treats as having no "last argument").
    ///
    /// The update is applied in-place so that attributes on `_` (notably
    /// `readonly`) are preserved: attempting to update a readonly `_` is a
    /// silent no-op, matching bash's observable stdout behavior.
    pub(crate) fn update_last_arg_variable(&mut self, last_arg: Option<String>) {
        // Bash refuses to update a readonly `_`, emitting an error to stderr
        // on each attempt. We silently skip the update here — the observable
        // stdout effect ($_ stays unchanged) matches bash; the missing stderr
        // diagnostics are harmless.
        if self
            .env
            .get_using_policy("_", crate::env::EnvironmentLookup::Anywhere)
            .is_some_and(|v| v.is_readonly())
        {
            return;
        }

        // Replace the variable entirely (fresh, non-exported). This matches
        // bash, which never exports `_` — even under `set -a` — and always
        // clears any previously-set attributes (except readonly, handled
        // above).
        let value = last_arg.unwrap_or_default();
        let _ = self
            .env
            .set_global("_", crate::variables::ShellVariable::new(value));
    }

    /// Captures the state the last command left behind; see [`SavedCommandStatus`].
    pub fn save_command_status(&self) -> SavedCommandStatus {
        SavedCommandStatus {
            exit_status: self.last_exit_status,
            exit_status_change_count: self.last_exit_status_change_count,
            pipeline_statuses: self.last_pipeline_statuses.clone(),
            last_arg: self.env_str("_").map(|value| value.into_owned()),
        }
    }

    /// Reapplies a snapshot, exit-status change counter included. Consumes it; `clone` it to
    /// put the same one back more than once, e.g. between successive hook functions.
    ///
    /// # Arguments
    ///
    /// * `saved` - The snapshot to restore.
    pub fn restore_command_status(&mut self, saved: SavedCommandStatus) {
        self.last_pipeline_statuses = saved.pipeline_statuses;
        // Assigned directly rather than through `set_last_exit_status`, which would bump
        // the change counter we're about to put back.
        self.last_exit_status = saved.exit_status;
        self.last_exit_status_change_count = saved.exit_status_change_count;
        match saved.last_arg {
            Some(last_arg) => self.update_last_arg_variable(Some(last_arg)),
            // `_` was unset when the snapshot was taken, so put it back that way. Unsetting
            // a readonly `_` fails; ignore that, as `update_last_arg_variable` does.
            None => _ = self.env.unset("_"),
        }
    }

    /// Applies errexit semantics to a result if enabled and appropriate.
    /// This should be called at "statement boundaries" where errexit should be checked.
    ///
    /// # Arguments
    ///
    /// * `result` - The execution result to potentially modify.
    pub const fn apply_errexit_if_enabled(&self, result: &mut ExecutionResult) {
        if self.options.exit_on_nonzero_command_exit
            && !result.is_success()
            && result.is_normal_flow()
        {
            result.next_control_flow = ExecutionControlFlow::ExitShell;
        }
    }

    /// Returns the keywords that are reserved by the shell, in the order bash lists them.
    pub(crate) fn get_keywords(&self) -> impl IntoIterator<Item = &'static str> {
        keywords::keywords(self.options.sh_mode)
    }

    /// Returns the launcher that starts the processes the shell runs.
    pub const fn process_launcher(&self) -> &SE::ProcessLauncher {
        &self.process_launcher
    }

    /// Returns the spawner that starts the tasks the shell runs concurrently with
    /// itself.
    pub const fn task_spawner(&self) -> &SE::TaskSpawner {
        &self.task_spawner
    }

    /// Checks if the given string is a keyword reserved in this shell.
    ///
    /// # Arguments
    ///
    /// * `s` - The string to check.
    pub fn is_keyword(&self, s: &str) -> bool {
        keywords::keywords(self.options.sh_mode).any(|keyword| keyword == s)
    }

    pub(crate) const fn last_exit_status_change_count(&self) -> usize {
        self.last_exit_status_change_count
    }

    pub(crate) const fn command_number(&self) -> usize {
        self.command_number
    }
}

/// Snapshot of the state the last command left behind: `$?`, `PIPESTATUS`, and `$_`.
///
/// Take one with [`Shell::save_command_status`] and put it back with
/// [`Shell::restore_command_status`] around anything the user didn't type -- a shell hook,
/// `PROMPT_COMMAND`, prompt expansion -- so it stays invisible to the next command.
#[derive(Clone, Debug)]
pub struct SavedCommandStatus {
    exit_status: u8,
    exit_status_change_count: usize,
    pipeline_statuses: Vec<u8>,
    last_arg: Option<String>,
}

#[inherent::inherent]
impl<SE: extensions::ShellExtensions> ShellState for Shell<SE> {
    /// Returns whether or not this shell is a subshell.
    pub fn is_subshell(&self) -> bool {
        self.depth > 0
    }

    /// Returns the last "SECONDS" captured time.
    pub fn last_stopwatch_time(&self) -> std::time::SystemTime {
        self.last_stopwatch_time
    }

    /// Returns the last "SECONDS" offset requested.
    pub fn last_stopwatch_offset(&self) -> u32 {
        self.last_stopwatch_offset
    }

    /// Returns the shell environment containing variables.
    pub fn env(&self) -> &ShellEnvironment {
        &self.env
    }

    /// Returns a mutable reference to the shell environment.
    pub fn env_mut(&mut self) -> &mut ShellEnvironment {
        &mut self.env
    }

    /// Returns the shell's runtime options.
    pub fn options(&self) -> &RuntimeOptions {
        &self.options
    }

    /// Returns a mutable reference to the shell's runtime options.
    pub fn options_mut(&mut self) -> &mut RuntimeOptions {
        &mut self.options
    }

    /// Returns the shell's aliases.
    pub fn aliases(&self) -> &HashMap<String, String> {
        &self.aliases
    }

    /// Returns a mutable reference to the shell's aliases.
    pub fn aliases_mut(&mut self) -> &mut HashMap<String, String> {
        &mut self.aliases
    }

    /// Returns the shell's job manager.
    pub fn jobs(&self) -> &jobs::JobManager {
        &self.jobs
    }

    /// Returns a mutable reference to the shell's job manager.
    pub fn jobs_mut(&mut self) -> &mut jobs::JobManager {
        &mut self.jobs
    }

    /// Returns the shell's trap handler configuration.
    pub fn traps(&self) -> &crate::traps::TrapHandlerConfig {
        &self.traps
    }

    /// Returns a mutable reference to the shell's trap handler configuration.
    pub fn traps_mut(&mut self) -> &mut crate::traps::TrapHandlerConfig {
        &mut self.traps
    }

    /// Returns the shell's directory stack.
    pub fn directory_stack(&self) -> &[PathBuf] {
        &self.directory_stack
    }

    /// Returns a mutable reference to the shell's directory stack.
    pub fn directory_stack_mut(&mut self) -> &mut Vec<PathBuf> {
        &mut self.directory_stack
    }

    /// Returns the statuses of commands in the last pipeline.
    pub fn last_pipeline_statuses(&self) -> &[u8] {
        &self.last_pipeline_statuses
    }

    /// Returns a mutable reference to the statuses of commands in the last pipeline.
    pub fn last_pipeline_statuses_mut(&mut self) -> &mut Vec<u8> {
        &mut self.last_pipeline_statuses
    }

    /// Returns the shell's program location cache.
    pub fn program_location_cache(&self) -> &pathcache::PathCache {
        &self.program_location_cache
    }

    /// Returns a mutable reference to the shell's program location cache.
    pub fn program_location_cache_mut(&mut self) -> &mut pathcache::PathCache {
        &mut self.program_location_cache
    }

    /// Returns the shell's completion configuration.
    pub fn completion_config(&self) -> &crate::completion::Config {
        &self.completion.config
    }

    /// Returns a mutable reference to the shell's completion configuration.
    pub fn completion_config_mut(&mut self) -> &mut crate::completion::Config {
        &mut self.completion.config
    }

    /// Returns the shell's open files.
    pub fn open_files(&self) -> &openfiles::OpenFiles {
        &self.open_files
    }

    /// Returns a mutable reference to the shell's open files.
    pub fn open_files_mut(&mut self) -> &mut openfiles::OpenFiles {
        &mut self.open_files
    }

    /// Returns the *current* name of the shell ($0).
    /// Influenced by the current call stack.
    pub fn current_shell_name(&self) -> Option<Cow<'_, str>> {
        for frame in self.call_stack.iter() {
            // Executed scripts shadow the shell name.
            if frame.frame_type.is_run_script() {
                return Some(frame.frame_type.name());
            }
        }

        self.name.as_deref().map(|name| name.into())
    }

    /// Returns the current subshell depth; 0 is returned if this shell is not a subshell.
    pub fn depth(&self) -> usize {
        self.depth
    }

    /// Returns the call stack for the shell.
    pub fn call_stack(&self) -> &crate::callstack::CallStack {
        &self.call_stack
    }

    /// Returns the shell's history, if it exists.
    pub fn history(&self) -> Option<&crate::history::History> {
        self.history.as_ref()
    }

    /// Returns a mutable reference to the shell's history, if it exists.
    pub fn history_mut(&mut self) -> Option<&mut crate::history::History> {
        self.history.as_mut()
    }

    /// Returns the shell's official version string (if available).
    pub fn version(&self) -> Option<&str> {
        self.version.as_deref()
    }

    /// Returns the exit status of the last command executed in this shell.
    pub fn last_exit_status(&self) -> u8 {
        self.last_exit_status
    }

    /// Updates the last exit status, bumping `last_exit_status_change_count`. To *restore* a
    /// status rather than set one, use [`Self::restore_command_status`], which puts the
    /// counter back too.
    pub fn set_last_exit_status(&mut self, status: u8) {
        self.last_exit_status = status;
        self.last_exit_status_change_count += 1;
    }

    /// Returns the key bindings helper for the shell.
    pub fn key_bindings(&self) -> Option<&KeyBindingsHelper> {
        self.key_bindings.as_ref()
    }

    /// Sets the key bindings helper for the shell.
    pub fn set_key_bindings(&mut self, key_bindings: Option<KeyBindingsHelper>) {
        self.key_bindings = key_bindings;
    }

    /// Returns the shell's current working directory.
    pub fn working_dir(&self) -> &Path {
        &self.working_dir
    }

    /// Returns the product display name for this shell.
    pub fn product_display_str(&self) -> Option<&str> {
        self.product_display_str.as_deref()
    }
}

impl<SE: extensions::ShellExtensions> Shell<SE> {
    /// Marks this shell as the shell of a command or process substitution.
    ///
    /// A process it starts is not the process of the background job it may be part of.
    pub(crate) fn enter_substitution(&mut self) {
        self.substitution_depth += 1;
        self.own_background_pid = None;
        self.owns_background_job = false;
    }

    /// Waits for every background job to start its first process or to end.
    ///
    /// Call it before the shell exits: a job runs as a task of this process, so a job that
    /// has not yet started the program it is for would never start it.
    pub async fn wait_for_background_jobs_to_start(&self) {
        self.release_started();
        self.jobs.wait_for_jobs_to_start().await;
    }

    /// Lets the background jobs this shell has just started run for a moment, as bash's
    /// forked children run while bash goes on. Call it when the script has ended.
    pub async fn yield_to_background_jobs(&self) {
        let last_jobs = async {
            self.start_order.yield_to_last_started().await;
            // A job that has yet to start its program may still fail, and say so.
            self.jobs.wait_for_jobs_to_start().await;
        };
        let limit = crate::start_order::LONGEST_LAST_YIELD;
        let _ = tokio::time::timeout(limit, last_jobs).await;
    }

    /// Returns the order this shell starts other shells in.
    pub(crate) const fn start_order(&self) -> &crate::start_order::StartOrder {
        &self.start_order
    }

    /// Lets the background jobs run for a moment before this shell runs a command of the
    /// given name, if bash would fork for it: a program, as no function or builtin has
    /// the name. bash's child opens the program's files and reports if there is none.
    pub(crate) async fn fork_to_run(&self, name: &str) {
        if self.start_order.holds_jobs()
            && self.funcs.get(name).is_none()
            && !self
                .builtins
                .get(name)
                .is_some_and(crate::builtins::Registration::is_enabled)
        {
            self.start_order.yield_to_started().await;
        }
    }

    /// Lets the background jobs and process substitutions this shell started run: it forks
    /// again.
    pub(crate) fn release_jobs(&self) {
        let _ = self.start_order.release_jobs();
    }

    /// Lets the shells this shell started run: it is past where a forked child would be
    /// running too.
    pub(crate) fn release_started(&self) {
        let _ = self.start_order.release();
    }

    /// Lets the background jobs run for a moment, as while bash forks, and gives each its
    /// process ID. Call it before a shell is cloned from this one, which lists the jobs.
    pub(crate) async fn fork_with_settled_jobs(&self) {
        self.start_order.yield_to_started().await;
        self.settle_background_pids().await;
    }

    /// Lets the background jobs run and gives each its process ID, which waits a short
    /// time for the job's first process. Call it before the IDs are read.
    pub async fn settle_background_pids(&self) {
        let _ = self.start_order.release_jobs();
        if let Some(pid) = &self.last_background_pid {
            pid.settled().await;
        }
        self.jobs.settle_background_pids().await;
    }

    /// Waits, for at most `limit`, for the output process substitutions (`>(...)`) of the
    /// script to end.
    ///
    /// Call it when the script has ended and its output files are closed: such a command
    /// often writes its last output only then, and it runs as a task of this process.
    pub async fn wait_for_output_substitutions(&self, limit: std::time::Duration) {
        self.output_substitutions.wait_for_none(Some(limit)).await;
    }

    /// Waits for the input process substitutions (`<(...)`) of the script to end, for at
    /// most `limit` if there is one.
    ///
    /// Such a command may go on after the command that read it, as its process does after
    /// bash exits, and it runs as a task of this process. Call it with a short limit when
    /// the script has ended, for what the command says right then, and without one when
    /// the script's caller has its exit status.
    pub async fn wait_for_input_substitutions(&self, limit: Option<std::time::Duration>) {
        self.input_substitutions.wait_for_none(limit).await;
    }

    /// Counts a running input process substitution until the returned guard is dropped.
    pub(crate) fn track_input_substitution(&self) -> jobs::RunningGuard {
        self.input_substitutions.track()
    }

    /// Counts a running output process substitution until the returned guard is dropped.
    /// Returns `None` in a background job, which nothing waits for.
    pub(crate) fn track_output_substitution(&self) -> Option<jobs::RunningGuard> {
        self.own_background_pid
            .is_none()
            .then(|| self.output_substitutions.track())
    }

    /// Returns how many command and process substitutions this shell is nested in.
    pub(crate) const fn substitution_depth(&self) -> usize {
        self.substitution_depth
    }

    /// Returns the exit status to end with, in the shell of a background job that a signal
    /// was sent to.
    pub(crate) fn background_job_killed_status(&self) -> Option<u8> {
        self.own_background_pid
            .as_ref()
            .and_then(jobs::BackgroundPid::killed_status)
    }

    /// Returns the exit status to stop with, in a shell of a background job that a signal
    /// was sent to. A job's shell that is ending after the signal runs on, to its end.
    pub(crate) fn stopped_by_job_signal(&self) -> Option<u8> {
        self.own_background_pid
            .as_ref()
            .filter(|job| !job.is_ending())
            .and_then(jobs::BackgroundPid::killed_status)
    }

    /// Records a process this shell started, for the background job it runs, if any.
    pub(crate) fn record_started_process(&self, pid: crate::sys::process::ProcessId) {
        if let Some(background_pid) = &self.own_background_pid {
            background_pid.record(pid);
        }
    }

    /// Returns whether bash would replace itself with the script: it is one simple command
    /// that names no function and no builtin, so a signal for the shell is the program's.
    pub fn script_is_one_program(&self, script: &str) -> bool {
        let Ok(program) = self.parse_string(script) else {
            return false;
        };
        match program.complete_commands.as_slice() {
            [brush_parser::ast::CompoundList(items)] => match items.as_slice() {
                [
                    brush_parser::ast::CompoundListItem(
                        list,
                        brush_parser::ast::SeparatorOperator::Sequence,
                    ),
                ] => crate::interp::is_one_program(list, self),
                _ => false,
            },
            _ => false,
        }
    }

    /// Returns the background job this shell runs, if it runs one.
    pub fn background_job(&self) -> Option<jobs::BackgroundPid> {
        self.own_background_pid.clone()
    }

    /// Makes this shell part of the given background job, as a shell that the job's shell
    /// runs in its place is: a signal sent to the job reaches the processes this shell
    /// starts, and ends this shell before its next command.
    ///
    /// `is_shell` tells whether this shell goes on as a shell, and does not just run one
    /// program in its own place. In a job that was one program, this shell is then the
    /// job's shell: the job's signals are for its traps.
    ///
    /// Returns whether this shell is the job's shell.
    pub fn join_background_job(&mut self, job: jobs::BackgroundPid, is_shell: bool) -> bool {
        self.traps.ignore_from_entry(job.ignored_signals());
        self.owns_background_job = !job.is_shell();
        if is_shell && self.owns_background_job {
            job.mark_as_shell();
        }
        self.own_background_pid = Some(job);
        self.sync_background_job_traps();
        self.owns_background_job
    }

    /// Returns the background job this shell is the shell of: the job's signals are for
    /// this shell's traps.
    pub fn owned_background_job(&self) -> Option<&jobs::BackgroundPid> {
        self.own_background_pid
            .as_ref()
            .filter(|_| self.owns_background_job)
    }

    /// Gives the background job this shell is the shell of a process ID, if it has none yet:
    /// a number that no process has.
    pub(crate) fn settle_own_background_job(&self) {
        if let Some(job) = self.owned_background_job() {
            job.settle_unused_if_pending();
        }
    }

    /// Tells the background job this shell is the shell of which signals the shell traps.
    pub fn sync_background_job_traps(&self) {
        if let Some(job) = self.owned_background_job() {
            job.set_trapped(self.traps.own_signal_dispositions());
        }
    }

    /// Returns whether the background job this shell is the shell of is one `( ... )`
    /// command.
    pub(crate) const fn background_job_is_subshell(&self) -> bool {
        self.background_job_is_subshell
    }

    /// Records that the background job this shell is the shell of is one `( ... )` command.
    pub(crate) const fn set_background_job_is_subshell(&mut self) {
        self.background_job_is_subshell = true;
    }

    /// Makes `subshell` the shell of the background job this shell is the shell of, if the
    /// job is the `( ... )` command that the subshell runs.
    pub(crate) fn hand_background_job_to_subshell(&self, subshell: &mut Self) {
        if self.owns_background_job && self.background_job_is_subshell {
            subshell.owns_background_job = true;
            subshell.sync_background_job_traps();
        }
    }

    /// Makes this shell the shell of a background job with the given process ID record.
    pub(crate) fn set_own_background_pid(&mut self, pid: jobs::BackgroundPid) {
        self.own_background_pid = Some(pid);
        self.owns_background_job = true;
        if !self.options.enable_job_control {
            self.traps.ignore_interrupts_as_job();
        }
        self.sync_background_job_traps();
    }

    /// Sets the process ID record that `$!` reads.
    pub(crate) fn set_last_background_pid(&mut self, pid: jobs::BackgroundPid) {
        self.last_background_pid = Some(pid);
    }

    /// Returns the process ID of the last background job, if it has one.
    pub fn last_background_pid(&self) -> Option<crate::sys::process::ProcessId> {
        self.last_background_pid
            .as_ref()
            .and_then(jobs::BackgroundPid::get)
    }

    /// Attaches an ashen execution guard and removes any reserved control FDs
    /// from the shell's open file table.
    pub fn set_execution_guard(&mut self, guard: Arc<dyn crate::guard::ExecutionGuard>) {
        let reserved: Vec<ShellFd> = self
            .open_files
            .iter_fds()
            .map(|(fd, _)| fd)
            .filter(|fd| guard.is_reserved_fd(*fd))
            .collect();
        for fd in reserved {
            self.open_files.remove_fd(fd);
        }
        self.execution_guard = Some(guard);
    }

    /// Returns the attached ashen execution guard, if any.
    pub fn execution_guard(&self) -> Option<&Arc<dyn crate::guard::ExecutionGuard>> {
        self.execution_guard.as_ref()
    }

    /// Returns true if the attached ashen guard has latched a `DenyAbort`.
    pub fn is_policy_aborted(&self) -> bool {
        self.execution_guard
            .as_ref()
            .is_some_and(|g| g.is_aborted())
    }

    /// Returns the current nested evaluation depth (`eval`/`source`/`trap`/`fc`).
    pub fn nested_eval_depth(&self) -> u32 {
        self.nested_eval_depth
    }

    /// Returns how many loops this shell is running, one inside the other. `break` and
    /// `continue` do nothing outside a loop.
    pub const fn loop_depth(&self) -> usize {
        self.loop_depth
    }

    /// Returns how many compound commands this shell is running, one inside the other.
    pub(crate) const fn compound_depth(&self) -> usize {
        self.compound_depth
    }

    pub(crate) const fn enter_compound_command(&mut self) {
        self.compound_depth += 1;
    }

    pub(crate) const fn leave_compound_command(&mut self) {
        self.compound_depth = self.compound_depth.saturating_sub(1);
    }

    /// Holds back the report of a command a signal killed, which may be the shell's last.
    pub fn hold_killed_command(&mut self, command: crate::results::KilledCommand) {
        self.held_killed_command = Some(command);
    }

    /// Takes the command a signal killed that the shell held back because nothing ran
    /// after it. A shell that bash would have replaced with that command ends as the
    /// command ended; any other reports it with [`Self::report_killed_command`].
    pub fn take_held_killed_command(&mut self) -> Option<crate::results::KilledCommand> {
        self.held_killed_command.take()
    }

    /// Returns whether any trap is set, be it for a signal or for `EXIT`, `ERR`,
    /// `DEBUG` or `RETURN`.
    pub fn has_traps(&self) -> bool {
        self.traps.iter_handlers().next().is_some()
    }

    pub(crate) const fn enter_loop(&mut self) {
        self.loop_depth += 1;
    }

    pub(crate) const fn leave_loop(&mut self) {
        self.loop_depth = self.loop_depth.saturating_sub(1);
    }

    /// Enters a nested evaluation frame (`eval`/`source`/`trap`/`fc`).
    pub fn enter_nested_eval(&mut self) {
        self.nested_eval_depth = self.nested_eval_depth.saturating_add(1);
    }

    /// Exits a nested evaluation frame.
    pub fn exit_nested_eval(&mut self) {
        self.nested_eval_depth = self.nested_eval_depth.saturating_sub(1);
    }
}

#[cfg(feature = "serde")]
fn default_error_formatter<EF: extensions::ErrorFormatter>() -> EF {
    EF::default()
}

#[cfg(feature = "serde")]
fn default_process_launcher<PL: extensions::ProcessLauncher>() -> PL {
    PL::default()
}

#[cfg(feature = "serde")]
fn default_task_spawner<TS: extensions::TaskSpawner>() -> TS {
    TS::default()
}

#[cfg(test)]
#[allow(clippy::panic_in_result_fn, reason = "assertions in a fallible test")]
mod tests {
    use super::*;

    /// `$_` round-trips through a snapshot, unset included, so an embedder that saves before
    /// running commands of its own gets back exactly what was there -- not an empty string.
    /// (The interactive loop can't reach the unset case: every command resets `$_`.)
    #[tokio::test]
    async fn saved_command_status_round_trips_last_arg() -> Result<(), error::Error> {
        let mut shell = Shell::builder()
            .profile(ProfileLoadBehavior::Skip)
            .rc(RcLoadBehavior::Skip)
            .build()
            .await?;

        shell.update_last_arg_variable(Some(String::from("saved")));
        let with_value = shell.save_command_status();

        shell.env.unset("_")?;
        let while_unset = shell.save_command_status();

        shell.restore_command_status(with_value);
        assert_eq!(shell.env_str("_").as_deref(), Some("saved"));

        shell.restore_command_status(while_unset);
        assert_eq!(shell.env_str("_"), None);

        Ok(())
    }

    #[tokio::test]
    async fn unset_env_str_contract_is_independent_of_ifs_default() -> Result<(), error::Error> {
        let mut shell = Shell::builder()
            .profile(ProfileLoadBehavior::Skip)
            .rc(RcLoadBehavior::Skip)
            .build()
            .await?;

        shell.env.set_global(
            "IFS",
            crate::ShellVariable::new(crate::ShellValue::Unset(
                crate::variables::ShellValueUnsetType::Untyped,
            )),
        )?;
        assert_eq!(shell.env_str("IFS").as_deref(), Some(""));
        assert_eq!(shell.ifs(), " \t\n");

        shell.env.set_global("IFS", crate::ShellVariable::new(""))?;
        assert_eq!(shell.env_str("IFS").as_deref(), Some(""));
        assert_eq!(shell.ifs(), "");

        Ok(())
    }
}
