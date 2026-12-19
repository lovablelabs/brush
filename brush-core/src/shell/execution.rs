//! Execution support for shell.

use std::io::Read as _;
use std::path::Path;

use crate::{
    ExecutionControlFlow, ExecutionParameters, ExecutionResult, ProcessGroupPolicy, SourceInfo,
    arithmetic::Evaluatable as _, callstack, error, interp::Execute as _, openfiles,
};

/// The most line prefixes of a script that are parsed to find the commands before a syntax error.
const MAX_PREFIX_PARSE_ATTEMPTS: usize = 256;

impl<SE: crate::extensions::ShellExtensions> crate::Shell<SE> {
    /// Returns the default execution parameters for this shell.
    pub fn default_exec_params(&self) -> ExecutionParameters {
        let mut params = ExecutionParameters::default();

        params.process_group_policy = if self.options.enable_job_control {
            ProcessGroupPolicy::NewProcessGroup
        } else {
            ProcessGroupPolicy::SameProcessGroup
        };

        params
    }

    pub(super) async fn source_if_exists(
        &mut self,
        path: impl AsRef<Path>,
        params: &ExecutionParameters,
    ) -> Result<bool, error::Error> {
        let path = path.as_ref();
        if path.exists() {
            // TODO(startup): an `exit` in a startup file should end the shell, but
            // `load_config` has no way to tell its caller to stop; until it does, the
            // file's result is dropped. Tracked by the compat case "exit in an rc file
            // ends the shell".
            let _ = self
                .source_script(path, std::iter::empty::<String>(), params)
                .await?;
            Ok(true)
        } else {
            tracing::debug!("skipping non-existent file: {}", path.display());
            Ok(false)
        }
    }

    /// Source the given file as a shell script, returning the execution result.
    ///
    /// # Arguments
    ///
    /// * `path` - The path to the file to source.
    /// * `args` - The arguments to pass to the script as positional parameters.
    /// * `params` - Execution parameters.
    pub async fn source_script<S: Into<String>, P: AsRef<Path>, I: Iterator<Item = S>>(
        &mut self,
        path: P,
        args: I,
        params: &ExecutionParameters,
    ) -> Result<ExecutionResult, error::Error> {
        self.parse_and_execute_script_file(
            path.as_ref(),
            args,
            params,
            callstack::ScriptCallType::Source,
        )
        .await
    }

    /// Source an already parsed program, as [`Self::source_script`] sources a file: in a
    /// script's call frame, with `args` as its positional parameters. A library sourced by
    /// many scripts then needs parsing only once.
    ///
    /// Parsing is the caller's job. A parse error never reaches this function, so it is not
    /// reported as fatal the way [`Self::source_script`] reports one. The program also keeps
    /// the [`Self::parser_options`] it was parsed with (e.g., extended globbing), so a cache
    /// of parsed programs should be keyed on them.
    ///
    /// # Arguments
    ///
    /// * `program` - The parsed program to run.
    /// * `source_info` - Where the program came from, for its call frame and errors.
    /// * `args` - The arguments to pass to the script as positional parameters.
    /// * `params` - Execution parameters.
    pub async fn source_program<S: Into<String>, I: Iterator<Item = S>>(
        &mut self,
        program: &brush_parser::ast::Program,
        source_info: &crate::SourceInfo,
        args: I,
        params: &ExecutionParameters,
    ) -> Result<ExecutionResult, error::Error> {
        self.run_in_script_frame(
            callstack::ScriptCallType::Source,
            source_info,
            args,
            ParsedScript::from(Ok(program)),
            params,
        )
        .await
    }

    /// Parse and execute the given file as a shell script, returning the execution result.
    ///
    /// # Arguments
    ///
    /// * `path` - The path to the file to source.
    /// * `args` - The arguments to pass to the script as positional parameters.
    /// * `params` - Execution parameters.
    /// * `call_type` - The type of script call being made.
    async fn parse_and_execute_script_file<
        S: Into<String>,
        P: AsRef<Path>,
        I: Iterator<Item = S>,
    >(
        &mut self,
        path: P,
        args: I,
        params: &ExecutionParameters,
        call_type: callstack::ScriptCallType,
    ) -> Result<ExecutionResult, error::Error> {
        let path = path.as_ref();
        tracing::debug!("sourcing: {}", path.display());

        let opened_file: openfiles::OpenFile = self.open_source_file(path, params)?;

        if opened_file.is_dir() {
            return Err(error::ErrorKind::FailedSourcingFile(
                path.to_owned(),
                std::io::Error::from(std::io::ErrorKind::IsADirectory),
            )
            .into());
        }

        let source_info = crate::SourceInfo::from(path.to_owned());
        let mut script = Vec::new();
        let mut opened_file = opened_file;
        opened_file
            .read_to_end(&mut script)
            .map_err(|e| error::ErrorKind::FailedSourcingFile(path.to_owned(), e))?;
        let parsed = match std::str::from_utf8(&script) {
            Ok(script) => self.parse_script(script),
            Err(_) => ParsedScript::from(self.parse(script.as_slice())),
        };

        // As bash does, show the line of an unexpected token after the error.
        let error_line = match (&parsed.result, std::str::from_utf8(&script)) {
            (Err(brush_parser::ParseError::ParsingNear(position, _)), Ok(script)) => script
                .lines()
                .nth(position.line.saturating_sub(1))
                .map(|text| (position.line, text.to_owned())),
            _ => None,
        };

        self.enter_nested_eval();
        let res = self
            .run_in_script_frame(call_type, &source_info, args, parsed, params)
            .await;
        self.exit_nested_eval();
        if let Some((line, text)) = error_line {
            let source_line = error::Error::from(error::ErrorKind::SyntaxErrorSourceLineIn(
                source_info.source.clone(),
                line,
                text,
            ));
            let _ = self.display_error(&mut params.stderr(self), &source_line);
        }
        res
    }

    /// Parses a script. As in bash, a here-document that the input ends in is ended there,
    /// with a warning.
    ///
    /// Bash reads a script one command at a time, so it runs the commands before a syntax
    /// error, or before the command of such a here-document, before it reports either.
    fn parse_script(&mut self, script: &str) -> ParsedScript<brush_parser::ast::Program> {
        let result = self.parse_string(script);
        let Err(err) = &result else {
            return ParsedScript::from(result);
        };
        let before_error = script.len().saturating_sub(1);
        let Some(open) = close_open_here_documents(script, err) else {
            let first = self.parse_commands_before(script, before_error);
            return ParsedScript {
                result,
                first,
                warnings: None,
            };
        };

        let lines = script.lines().count();
        let (result, first) = match self.parse_string(open.closed) {
            // The input also ends inside a command, at the script's own last line.
            Err(brush_parser::ParseError::UnexpectedEndOfFile { command, .. }) => (
                Err(brush_parser::ParseError::UnexpectedEndOfFile {
                    line: lines + 1,
                    command,
                }),
                self.parse_commands_before(script, before_error),
            ),
            Err(_) => {
                let first = self.parse_commands_before(script, before_error);
                return ParsedScript {
                    result,
                    first,
                    warnings: None,
                };
            }
            Ok(mut program) => {
                let first = self
                    .parse_commands_before(script, open.first_line_start)
                    .filter(|first| starts_with(&program, first));
                if let Some(first) = &first {
                    program
                        .complete_commands
                        .drain(..first.complete_commands.len());
                }
                (Ok(program), first)
            }
        };
        ParsedScript {
            result,
            first,
            // bash warns once it reaches the end of the input, at the last line.
            warnings: Some((lines, open.warnings)),
        }
    }

    /// Returns the complete commands on the whole lines within the first `limit` bytes of a
    /// script: those before its syntax error, or before an unfinished here-document.
    fn parse_commands_before(
        &self,
        script: &str,
        limit: usize,
    ) -> Option<brush_parser::ast::Program> {
        let options = self.parser_options();
        script
            .match_indices('\n')
            .rev()
            .map(|(line_end, _)| &script[..=line_end])
            .filter(|prefix| prefix.len() <= limit && !ends_with_line_continuation(prefix))
            .take(MAX_PREFIX_PARSE_ATTEMPTS)
            .find_map(|prefix| {
                super::parsing::create_parser(prefix.as_bytes(), &options)
                    .parse_program()
                    .ok()
            })
            .filter(|program| !program.complete_commands.is_empty())
    }

    /// Runs a script as bash does, which reads it one command at a time: first the commands
    /// before a syntax error or an unfinished here-document, then the warnings for such
    /// here-documents, and then the rest of the script, or the report of its error.
    async fn run_parsed_script<P: std::borrow::Borrow<brush_parser::ast::Program>>(
        &mut self,
        script: ParsedScript<P>,
        source_info: &crate::SourceInfo,
        params: &ExecutionParameters,
    ) -> Result<ExecutionResult, error::Error> {
        if let Some(first) = script.first {
            let result = self
                .run_parsed_result(Ok(first), source_info, params)
                .await?;
            // The script ended before the shell read the rest of it.
            if !result.is_normal_flow() {
                return Ok(result);
            }
        }

        if let Some((line, warnings)) = script.warnings {
            self.set_current_line(line);
            for warning in warnings {
                let warning = error::Error::from(error::ErrorKind::Warning(warning));
                let _ = self.display_error(&mut params.stderr(self), &warning);
            }
        }

        self.run_parsed_result(script.result, source_info, params)
            .await
    }

    /// Runs a script's program in a new call frame for the script, as every way of running
    /// a script file or a parsed program as a script does: enters the frame, runs the
    /// program (or reports why it failed to parse), reports any error, and ends the
    /// script's `return` at the script's boundary.
    ///
    /// # Arguments
    ///
    /// * `call_type` - The type of script call being made.
    /// * `source_info` - Where the script came from, for its call frame and errors.
    /// * `args` - The arguments to pass to the script as positional parameters.
    /// * `script` - The script's parsed program, or the error parsing it failed with.
    /// * `params` - Execution parameters.
    async fn run_in_script_frame<
        S: Into<String>,
        I: Iterator<Item = S>,
        P: std::borrow::Borrow<brush_parser::ast::Program>,
    >(
        &mut self,
        call_type: callstack::ScriptCallType,
        source_info: &crate::SourceInfo,
        args: I,
        script: ParsedScript<P>,
        params: &ExecutionParameters,
    ) -> Result<ExecutionResult, error::Error> {
        let mut result = self
            .enter_script(call_type, source_info, args.map(Into::into))
            .run_parsed_script(script, source_info, params)
            .await?;

        // A `return` that ended the script has been used up at the script's boundary. All
        // other control flow is preserved.
        if matches!(
            result.next_control_flow,
            ExecutionControlFlow::ReturnFromFunctionOrScript
        ) {
            result.next_control_flow = ExecutionControlFlow::Normal;
        }

        Ok(result)
    }

    /// Executes the given string as a shell program, returning the resulting exit status.
    ///
    /// # Arguments
    ///
    /// * `command` - The command to execute.
    /// * `source_info` - Information about the source of the command text.
    /// * `params` - Execution parameters.
    pub async fn run_string<S: Into<String>>(
        &mut self,
        command: S,
        source_info: &crate::SourceInfo,
        params: &ExecutionParameters,
    ) -> Result<ExecutionResult, error::Error> {
        let command: String = command.into();
        let parsed = self.parse_script(&command);

        // As bash does, show the line of an unexpected token after the error.
        let error_line = match &parsed.result {
            Err(brush_parser::ParseError::ParsingNear(position, _)) => command
                .lines()
                .nth(position.line.saturating_sub(1))
                .map(|text| (position.line, text.to_owned())),
            _ => None,
        };

        let result = self.run_parsed_script(parsed, source_info, params).await;
        if let Some((line, text)) = error_line {
            let source_line =
                error::Error::from(error::ErrorKind::SyntaxErrorSourceLine(line, text));
            let _ = self.display_error(&mut params.stderr(self), &source_line);
        }
        result
    }

    /// Executes the given command, provided to a shell executable on the command
    /// line (i.e., via `-c`).
    ///
    /// It is expected that the shell will not be used for any further execution
    /// after this command; this function will perform any necessary shell exit
    /// handling.
    ///
    /// # Arguments
    ///
    /// * `command` - The command to execute.
    pub async fn run_dash_c_command<S: Into<String>>(
        &mut self,
        command: S,
    ) -> Result<ExecutionResult, error::Error> {
        self.start_command_string_mode();

        // Execute the command string.
        let params = self.default_exec_params();
        let source_info = SourceInfo::from("-c");
        let mut result = self.run_string(command, &source_info, &params).await?;
        self.wait_for_background_jobs_to_start().await;

        self.end_command_string_mode()?;

        // Give the shell a chance to run on-exit tasks. An `exit` there sets the shell's
        // status; a failure there doesn't change the command's outcome.
        if let Ok(Some(status)) = self.run_exit_trap().await {
            result.exit_code = status.into();
        }

        Ok(result)
    }

    /// Executes the given script file, returning the resulting exit status.
    ///
    /// It is expected that the shell will not be used for any further execution
    /// after this command; this function will perform any necessary shell exit
    /// handling.
    ///
    /// # Arguments
    ///
    /// * `script_path` - The path to the script file to execute.
    /// * `args` - The arguments to pass to the script as positional parameters.
    pub async fn run_script<S: Into<String>, P: AsRef<Path>, I: Iterator<Item = S>>(
        &mut self,
        script_path: P,
        args: I,
    ) -> Result<ExecutionResult, error::Error> {
        let params = self.default_exec_params();
        let mut result = self
            .parse_and_execute_script_file(
                script_path.as_ref(),
                args,
                &params,
                callstack::ScriptCallType::Run,
            )
            .await?;

        // Give the shell a chance to run on-exit tasks. An `exit` there sets the shell's
        // status; a failure there doesn't change the script's outcome.
        if let Ok(Some(status)) = self.run_exit_trap().await {
            result.exit_code = status.into();
        }

        Ok(result)
    }

    pub(crate) async fn run_parsed_result<P: std::borrow::Borrow<brush_parser::ast::Program>>(
        &mut self,
        parse_result: Result<P, brush_parser::ParseError>,
        source_info: &crate::SourceInfo,
        params: &ExecutionParameters,
    ) -> Result<ExecutionResult, error::Error> {
        // If parsing succeeded, run the program. As in bash, a parse error ends the shell;
        // outside POSIX mode, one in `eval`, a sourced script or a trap handler only fails
        // that command.
        // bash ends with the status of the last command, if that failed, when the script
        // stops inside a quote, a `` ` `` or a `${`.
        let status_before = self.last_exit_status();
        let keeps_failed_status = self.nested_eval_depth() == 0
            && status_before != 0
            && matches!(
                &parse_result,
                Err(brush_parser::ParseError::Tokenizing {
                    inner: brush_parser::TokenizerError::UnterminatedSingleQuote(..)
                        | brush_parser::TokenizerError::UnterminatedAnsiCQuote(..)
                        | brush_parser::TokenizerError::UnterminatedDoubleQuote(..)
                        | brush_parser::TokenizerError::UnterminatedBackquote(..)
                        | brush_parser::TokenizerError::UnterminatedVariable,
                    ..
                })
            );
        let result = match parse_result {
            Ok(prog) => prog.borrow().execute(self, params).await,
            Err(parse_err) => {
                let err = error::Error::from(error::ErrorKind::ParseError(
                    parse_err,
                    source_info.clone(),
                ));
                Err(
                    if self.nested_eval_depth() > 0 && !self.options.posix_mode {
                        err
                    } else {
                        err.into_fatal()
                    },
                )
            }
        };

        // Report any errors.
        match result {
            Ok(result) => Ok(result),
            Err(err) => {
                let _ = self.display_error(&mut params.stderr(self), &err);

                let mut result = err.into_result(self);
                if keeps_failed_status {
                    result.exit_code = status_before.into();
                }
                self.set_last_exit_status(result.exit_code.into());

                Ok(result)
            }
        }
    }

    /// Executes the given parsed shell program, returning the resulting exit status.
    ///
    /// # Arguments
    ///
    /// * `program` - The program to execute.
    /// * `params` - Execution parameters.
    pub async fn run_program(
        &mut self,
        program: brush_parser::ast::Program,
        params: &ExecutionParameters,
    ) -> Result<ExecutionResult, error::Error> {
        program.execute(self, params).await
    }

    /// Evaluate the given arithmetic expression, returning the result.
    pub fn eval_arithmetic(
        &mut self,
        expr: &brush_parser::ast::ArithmeticExpr,
    ) -> Result<i64, error::Error> {
        Ok(expr.eval(self)?)
    }
}

/// Returns whether a script prefix ends in a backslash-newline, which joins its last line to
/// the line after it.
fn ends_with_line_continuation(prefix: &str) -> bool {
    let line = prefix.strip_suffix('\n').unwrap_or(prefix);
    let backslashes = line.len() - line.trim_end_matches('\\').len();
    backslashes % 2 == 1
}

/// A script as parsed, with what bash does before it runs or reports the last of it.
struct ParsedScript<P> {
    /// The program to run, or the error parsing the script failed with.
    result: Result<P, brush_parser::ParseError>,
    /// The commands to run first, which `result` leaves out: those before a syntax error
    /// or before the command of an unfinished here-document.
    first: Option<brush_parser::ast::Program>,
    /// The warnings for the here-documents the script ends in, and the line they are on.
    warnings: Option<(usize, Vec<String>)>,
}

impl<P> From<Result<P, brush_parser::ParseError>> for ParsedScript<P> {
    fn from(result: Result<P, brush_parser::ParseError>) -> Self {
        Self {
            result,
            first: None,
            warnings: None,
        }
    }
}

/// A script that ends in here-documents, with those ended.
struct OpenHereDocuments {
    /// The script with the missing end tags added.
    closed: String,
    /// A warning for each here-document.
    warnings: Vec<String>,
    /// Where the line of the first such here-document's tag starts in the script.
    first_line_start: usize,
}

/// Returns whether `program` starts with the commands of `first`.
fn starts_with(program: &brush_parser::ast::Program, first: &brush_parser::ast::Program) -> bool {
    let commands = &first.complete_commands;
    program.complete_commands.len() > commands.len()
        && std::iter::zip(&program.complete_commands, commands)
            .all(|(command, first)| command.to_string() == first.to_string())
}

/// Returns `script` with the end tags added that its here-documents lack at the end of the
/// input, and a warning for each.
fn close_open_here_documents(
    script: &str,
    err: &brush_parser::ParseError,
) -> Option<OpenHereDocuments> {
    let brush_parser::ParseError::Tokenizing {
        inner: brush_parser::TokenizerError::UnterminatedHereDocuments(tags, positions),
        ..
    } = err
    else {
        return None;
    };

    let mut closed = script.to_owned();
    if !closed.ends_with('\n') {
        closed.push('\n');
    }
    let mut open_documents = Vec::new();
    for (tag, position) in tags.split(", ").zip(positions.split(", ")) {
        let tag = brush_parser::unquote_str(tag.trim_matches('`'));
        closed.push_str(&tag);
        closed.push('\n');
        open_documents.push((tag, position));
    }
    let tokens = brush_parser::tokenize_str(&closed).unwrap_or_default();
    let first_line = open_documents
        .iter()
        .filter_map(|(_, position)| position.split(',').next()?.parse::<usize>().ok())
        .min()?;
    let first_line_start = script
        .split_inclusive('\n')
        .take(first_line.saturating_sub(1))
        .map(str::len)
        .sum();
    let warnings = open_documents
        .into_iter()
        .map(|(tag, position)| {
            let line = here_document_line(&tokens, position);
            format!("here-document at line {line} delimited by end-of-file (wanted `{tag}')")
        })
        .collect();
    Some(OpenHereDocuments {
        closed,
        warnings,
        first_line_start,
    })
}

/// Returns the line bash names a here-document by: the last line read before its body,
/// which is the line of its tag unless another here-document's body comes first. `position`
/// is where its tag is, as `line,column`.
fn here_document_line(tokens: &[brush_parser::Token], position: &str) -> String {
    let tag_line = position.split(',').next().unwrap_or_default();
    let body_line = tokens.windows(2).find_map(|pair| {
        let [tag, body] = pair else {
            return None;
        };
        // The tag's position is where the tag ends.
        let at_tag = {
            let end = &tag.location().end;
            format!("{},{}", end.line, end.column) == position
        };
        at_tag.then(|| body.location().start.line)
    });
    match body_line {
        Some(line) if line > 1 => (line - 1).to_string(),
        _ => tag_line.to_owned(),
    }
}
