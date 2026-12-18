use brush_core::{ExecutionResult, builtins};

/// Evaluate the given string as script.
#[derive(winnow_args::Args)]
#[arg(disable_help_short, disable_version_flag, disable_help_subcommand)]
pub(crate) struct EvalCommand {
    /// The script to evaluate.
    #[arg(positional, double_dash = "automatic")]
    args: Vec<String>,
}

brush_winnow_args_adapter::impl_parse_args!(EvalCommand);

impl<SE: brush_core::ShellExtensions> builtins::Builtin<SE> for EvalCommand {
    type Error = brush_core::Error;

    async fn execute(
        self,
        context: brush_core::ExecutionContext<'_, SE>,
    ) -> Result<brush_core::ExecutionResult, Self::Error> {
        if !self.args.is_empty() {
            let args_concatenated = self.args.join(" ");

            tracing::debug!("Applying eval to: {:?}", args_concatenated);

            // Our new source context is relative to the current position because we are only
            // providing the raw string being eval'd.
            // TODO(source-info): Provide the location of the specific tokens that make up
            // `self.args`.
            let source_info = context.shell.call_stack().current_pos_as_source_info();

            // Return the direct result of running the string; we intentionally
            // pass through the result and honor its requested control flow. eval
            // executes in the current environment, so all control flow (return,
            // exit, break, continue) should propagate.
            // The string's lines continue from the line of the `eval` command.
            let lines = context.shell.start_nested_lines(Some(1));
            let result = context
                .shell
                .run_string(args_concatenated, &source_info, &context.params)
                .await;
            context.shell.restore_nested_lines(lines);
            // An expansion error that would end the line ends the string alone.
            match result {
                Err(err)
                    if matches!(
                        err.kind(),
                        brush_core::ErrorKind::EvalError(_)
                            | brush_core::ErrorKind::BadSubstitution(_)
                            | brush_core::ErrorKind::BadSubstitutionIn(_)
                    ) =>
                {
                    context.shell.display_error(&mut context.stderr(), &err)?;
                    Ok(ExecutionResult::general_error())
                }
                result => result,
            }
        } else {
            Ok(ExecutionResult::success())
        }
    }
}
