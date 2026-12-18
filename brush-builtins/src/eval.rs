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
            // bash reports a syntax error in the string under `eval`, with the line.
            if let Err(err) = context.shell.parse_string(args_concatenated.as_str()) {
                let source = brush_core::SourceInfo::from("eval");
                let error_line = match &err {
                    brush_core::parser::ParseError::ParsingNear(position, _) => args_concatenated
                        .lines()
                        .nth(position.line.saturating_sub(1))
                        .map(|text| (position.line, text.to_owned())),
                    _ => None,
                };
                // bash reads the string a line at a time, so the lines before the error run.
                {
                    let (_, eval_line) = context.shell.error_location();
                    let lines: Vec<&str> = args_concatenated.lines().collect();
                    // An error with no token to point at may be on any line.
                    let error_at = error_line.as_ref().map_or(lines.len(), |(line, _)| *line);
                    let before = (1..error_at)
                        .rev()
                        .filter_map(|count| lines.get(..count).map(|lines| lines.join("\n")))
                        .find(|before| context.shell.parse_string(before.as_str()).is_ok());
                    if let Some(before) = before {
                        let nested = context.shell.start_nested_lines(Some(1));
                        let result = context
                            .shell
                            .run_string(before, &source_info, &context.params)
                            .await;
                        context.shell.restore_nested_lines(nested);
                        let result = result?;
                        if !result.is_normal_flow() {
                            return Ok(result);
                        }
                        if let Some(eval_line) = eval_line {
                            context.shell.set_current_line(eval_line);
                        }
                    }
                }
                let err =
                    brush_core::Error::from(brush_core::ErrorKind::ParseError(err, source.clone()));
                context.shell.display_error(&mut context.stderr(), &err)?;
                if let Some((line, text)) = error_line {
                    let source_line = brush_core::Error::from(
                        brush_core::ErrorKind::SyntaxErrorSourceLineIn(source.source, line, text),
                    );
                    context
                        .shell
                        .display_error(&mut context.stderr(), &source_line)?;
                }
                return Ok(ExecutionResult::new(2));
            }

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
