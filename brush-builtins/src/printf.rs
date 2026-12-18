use std::{ffi::OsString, io::Write, ops::ControlFlow};
use uucore::format;

use brush_core::{Error, ErrorKind, ExecutionResult, builtins, escape, expansion};

/// Format a string.
#[derive(winnow_args::Args)]
#[arg(disable_help_flag, disable_version_flag, disable_help_subcommand)]
pub(crate) struct PrintfCommand {
    /// If specified, the output of the command is assigned to this variable.
    #[arg(short = 'v', allow_hyphen_values)]
    output_variables: Vec<String>,

    /// Format string + arguments to the format string.
    #[arg(positional, stop_flags, required)]
    format_and_args: Vec<String>,
}

brush_winnow_args_adapter::impl_parse_args!(PrintfCommand);

impl<SE: brush_core::ShellExtensions> builtins::Builtin<SE> for PrintfCommand {
    type Error = brush_core::Error;

    async fn execute(
        self,
        context: brush_core::ExecutionContext<'_, SE>,
    ) -> Result<ExecutionResult, Self::Error> {
        // Every -v name must be valid, not just the last one, which is used.
        let parser_options = context.shell.parser_options();
        if let Some(invalid) = self
            .output_variables
            .iter()
            .find(|name| !valid_output_variable(name, &parser_options))
        {
            writeln!(
                context.stderr(),
                "{}{}: `{invalid}': not a valid identifier",
                context.error_prolog(),
                context.command_name
            )?;
            return Ok(ExecutionResult::new(2));
        }

        let time_zone = context.shell.env_str("TZ").map(|tz| tz.to_string());

        if let Some(variable_name) = self.output_variables.last() {
            // Format to a u8 vector. As in bash, what was formatted before an error is
            // still assigned.
            let mut result: Vec<u8> = vec![];
            let (format_and_args, invalid_numbers) =
                check_number_arguments(self.format_and_args.as_slice());
            let formatted = format(
                format_and_args.as_slice(),
                time_zone.as_deref(),
                &mut result,
            );

            // Convert to a string.
            let result_str = String::from_utf8(result).map_err(|_| {
                brush_core::ErrorKind::PrintfInvalidUsage("invalid UTF-8 output".into())
            })?;

            // Assign to the selected variable.
            expansion::assign_to_named_parameter(
                context.shell,
                &context.params,
                variable_name,
                result_str,
            )
            .await?;
            formatted?;
            report_invalid_numbers(&context, &invalid_numbers)
        } else {
            let (format_and_args, invalid_numbers) =
                check_number_arguments(self.format_and_args.as_slice());
            format(
                format_and_args.as_slice(),
                time_zone.as_deref(),
                context.stdout(),
            )?;
            context.stdout().flush()?;
            report_invalid_numbers(&context, &invalid_numbers)
        }
    }
}

/// Reports each argument that is not the number its conversion needs, as bash does. The
/// command fails if there is one.
fn report_invalid_numbers(
    context: &brush_core::ExecutionContext<'_, impl brush_core::ShellExtensions>,
    invalid_numbers: &[String],
) -> Result<ExecutionResult, brush_core::Error> {
    for number in invalid_numbers {
        writeln!(
            context.stderr(),
            "{}{}: {number}: invalid number",
            context.error_prolog(),
            context.command_name
        )?;
    }
    Ok(if invalid_numbers.is_empty() {
        ExecutionResult::success()
    } else {
        ExecutionResult::general_error()
    })
}

/// The kind of argument that a conversion, or a `*` width or precision, takes.
enum ArgumentKind {
    Integer,
    Float,
    Text,
}

/// Returns the kinds of the arguments that one use of `format` takes, in order.
fn argument_kinds(format: &str) -> Vec<ArgumentKind> {
    let mut kinds = Vec::new();
    let mut rest = format;
    while let Some(percent) = rest.find('%') {
        rest = &rest[percent + 1..];
        if let Some(after) = rest.strip_prefix('%') {
            rest = after;
            continue;
        }

        let modifiers_len = rest
            .find(|c: char| !matches!(c, '-' | '+' | ' ' | '#' | '0'..='9' | '.' | '\'' | '*'))
            .unwrap_or(rest.len());
        let (modifiers, after) = rest.split_at(modifiers_len);
        for _ in modifiers.matches('*') {
            kinds.push(ArgumentKind::Integer);
        }
        let length_len = after
            .find(|c: char| !matches!(c, 'h' | 'l' | 'L' | 'q' | 'j' | 'z' | 't'))
            .unwrap_or(after.len());
        kinds.push(match after[length_len..].chars().next() {
            Some('d' | 'i' | 'o' | 'u' | 'x' | 'X') => ArgumentKind::Integer,
            Some('e' | 'E' | 'f' | 'F' | 'g' | 'G' | 'a' | 'A') => ArgumentKind::Float,
            _ => ArgumentKind::Text,
        });
        rest = after;
    }
    kinds
}

/// Returns the format and its arguments with each argument that is not the number its
/// conversion needs replaced by the number at its start, or by 0. Also returns those
/// arguments as they were.
///
/// The formatter writes its own message for such an argument to the standard error of the
/// process, which is not that of the command.
fn check_number_arguments(format_and_args: &[String]) -> (Vec<String>, Vec<String>) {
    let mut invalid = Vec::new();
    let Some((format, args)) = format_and_args.split_first() else {
        return (Vec::new(), invalid);
    };
    let kinds = argument_kinds(format);
    let mut checked = vec![format.clone()];
    checked.extend(args.iter().enumerate().map(|(index, arg)| {
        let number_len = match kinds.get(index % kinds.len().max(1)) {
            Some(ArgumentKind::Integer) => integer_prefix_len(arg),
            Some(ArgumentKind::Float) => float_prefix_len(arg),
            Some(ArgumentKind::Text) | None => return arg.clone(),
        };
        if number_len == arg.len() && !arg.trim().is_empty() {
            return arg.clone();
        }
        invalid.push(arg.clone());
        let number = arg[..number_len].trim();
        if number.is_empty() || matches!(number, "+" | "-") {
            "0".to_owned()
        } else {
            number.to_owned()
        }
    }));
    (checked, invalid)
}

/// Returns the length of the integer at the start of `arg`, as C reads one in any base. An
/// argument that starts with a quote stands for the code of the character after it.
fn integer_prefix_len(arg: &str) -> usize {
    if arg.starts_with(['\'', '"']) {
        return arg.len();
    }
    let unsigned = arg.trim_start().trim_start_matches(['+', '-']);
    let start = arg.len() - unsigned.len();
    let (digits, radix, prefix_len) = match unsigned.get(..2) {
        Some("0x" | "0X") => (&unsigned[2..], 16, 2),
        _ if unsigned.starts_with('0') => (unsigned, 8, 0),
        _ => (unsigned, 10, 0),
    };
    let digits_len = digits
        .find(|c: char| !c.is_digit(radix))
        .unwrap_or(digits.len());
    if digits_len == 0 {
        // `0x` alone is the number 0 and then an `x`.
        return if prefix_len == 2 { start + 1 } else { 0 };
    }
    start + prefix_len + digits_len
}

/// Returns the length of the floating-point number at the start of `arg`.
fn float_prefix_len(arg: &str) -> usize {
    let integer_len = integer_prefix_len(arg);
    if integer_len == arg.len() {
        return integer_len;
    }
    let start = arg.len() - arg.trim_start().len();
    (start + 1..=arg.len())
        .rev()
        .filter(|end| arg.is_char_boundary(*end))
        .find(|end| arg[start..*end].parse::<f64>().is_ok())
        .unwrap_or(integer_len)
}

/// Whether `name` is a variable name, or one followed by a non-empty `[subscript]`,
/// by the grammar of an assignment's name. The subscript isn't evaluated here.
fn valid_output_variable(name: &str, options: &brush_parser::ParserOptions) -> bool {
    use brush_parser::ast::{AssignmentName, AssignmentValue};
    match brush_parser::word::parse_scalar_assignment(&format!("{name}="), options) {
        Ok(assignment) if !assignment.append => {
            matches!(&assignment.value, AssignmentValue::Scalar(word) if word.value.is_empty())
                && match assignment.name {
                    AssignmentName::VariableName(_) => true,
                    AssignmentName::ArrayElementName(_, index) => !index.is_empty(),
                }
        }
        _ => false,
    }
}

fn format(
    format_and_args: &[String],
    time_zone: Option<&str>,
    writer: impl Write,
) -> Result<(), brush_core::Error> {
    match format_and_args {
        // Handle format string with arguments using uucore
        [fmt, args @ ..] => match expand_time_conversions(fmt, args, time_zone) {
            Some((fmt, args)) => format_via_uucore(&fmt, args.iter(), writer),
            None => format_via_uucore(fmt, args.iter(), writer),
        },
        // Handle case with no format string (we shouldn't be able to get here since parsing
        // fails when the format string is missing)
        [] => Err(ErrorKind::PrintfInvalidUsage("missing operand".into()).into()),
    }
}

/// What a conversion in a format takes from the arguments.
enum Conversion {
    /// `%(datefmt)T`: a time in seconds since the epoch, formatted with `datefmt`.
    Time(String),
    Number,
    Text,
}

/// Rewrites a format that has `%(datefmt)T` conversions, which the formatter doesn't know:
/// each becomes `%s`, and its argument becomes the formatted time.
///
/// As in bash, a missing argument and `-1` mean now, and so does `-2`, which bash takes as
/// the time the shell started. Returns `None` for a format with no such conversion, or
/// with a `*` width or precision, which is formatted as it is.
fn expand_time_conversions(
    format: &str,
    args: &[String],
    time_zone: Option<&str>,
) -> Option<(String, Vec<String>)> {
    let mut rewritten = String::with_capacity(format.len());
    let mut conversions = Vec::new();
    let mut rest = format;
    while let Some(percent) = rest.find('%') {
        rewritten.push_str(&rest[..percent]);
        rest = &rest[percent + 1..];
        if let Some(after) = rest.strip_prefix('%') {
            rewritten.push_str("%%");
            rest = after;
            continue;
        }

        let modifiers_len = rest
            .find(|c: char| !matches!(c, '-' | '+' | ' ' | '#' | '0'..='9' | '.' | '\'' | '*'))
            .unwrap_or(rest.len());
        let (modifiers, after) = rest.split_at(modifiers_len);
        if modifiers.contains('*') {
            return None;
        }
        rewritten.push('%');
        rewritten.push_str(modifiers);

        if let Some(time) = after.strip_prefix('(')
            && let Some((date_format, after_time)) = time.split_once(')')
            && let Some(after_time) = after_time.strip_prefix('T')
        {
            rewritten.push('s');
            conversions.push(Conversion::Time(date_format.to_owned()));
            rest = after_time;
        } else {
            let length_len = after
                .find(|c: char| !matches!(c, 'h' | 'l' | 'L' | 'q' | 'j' | 'z' | 't'))
                .unwrap_or(after.len());
            let conversion = after[length_len..].chars().next();
            conversions.push(match conversion {
                Some('d' | 'i' | 'o' | 'u' | 'x' | 'X' | 'e' | 'E' | 'f' | 'F' | 'g' | 'G') => {
                    Conversion::Number
                }
                _ => Conversion::Text,
            });
            rest = after;
        }
    }
    rewritten.push_str(rest);

    if !conversions
        .iter()
        .any(|conversion| matches!(conversion, Conversion::Time(_)))
    {
        return None;
    }

    // The format is used again while arguments remain, so every use needs all its arguments.
    let uses = args.len().div_ceil(conversions.len()).max(1);
    let expanded = (0..uses * conversions.len())
        .map(|index| {
            let arg = args.get(index);
            match &conversions[index % conversions.len()] {
                Conversion::Time(date_format) => {
                    let seconds = arg
                        .and_then(|arg| arg.trim().parse::<i64>().ok())
                        .filter(|seconds| !matches!(seconds, -1 | -2));
                    brush_core::timing::format_epoch_seconds(seconds, date_format, time_zone)
                }
                Conversion::Number => arg.cloned().unwrap_or_else(|| "0".to_owned()),
                Conversion::Text => arg.cloned().unwrap_or_default(),
            }
        })
        .collect();
    Some((rewritten, expanded))
}

fn format_via_uucore(
    format_string: &str,
    args: impl Iterator<Item = impl Into<OsString>>,
    mut writer: impl Write,
) -> Result<(), brush_core::Error> {
    // Convert string arguments to FormatArgument::Unparsed
    let format_args: Vec<_> = args
        .map(|s| format::FormatArgument::Unparsed(s.into()))
        .collect();

    // Parse format string once. As in bash, the text before an invalid conversion is still
    // written, and then the conversion is reported.
    let (format_items, invalid_conversion) = parse_format_string(format_string)?;

    // Wrap the format arguments.
    let mut format_args_wrapper = format::FormatArguments::new(&format_args);

    // Determine whether the format string contains any specifiers that consume arguments. If it
    // doesn't, then we must only run through it once -- even when extra arguments are provided --
    // since otherwise we'd loop forever waiting for arguments that will never be consumed. This
    // matches the behavior of other shells, which print such a format string exactly once.
    let format_consumes_args = format_items
        .iter()
        .any(|(item, _)| matches!(item, format::FormatItem::Spec(_)));

    // Keep going until we've exhausted all format arguments. Also make sure to run at least once
    // even if there's no format arguments.
    while format_args.is_empty() || !format_args_wrapper.is_exhausted() {
        // Process all format items, in order. We'll bail when we're told to stop.
        for (item, backslash_quote) in &format_items {
            if let (format::FormatItem::Spec(format::Spec::QuotedString { position }), true) =
                (item, *backslash_quote)
            {
                let arg = format_args_wrapper.next_string(*position).to_string_lossy();
                let quoted = quote_printf_q(&arg);
                write!(writer, "{quoted}")?;
                continue;
            }

            let control_flow = item
                .write(&mut writer, &mut format_args_wrapper)
                .map_err(|e| match e {
                    // Propagate I/O errors directly so they can be handled appropriately
                    format::FormatError::IoError(io_err) => Error::from(io_err),
                    // Wrap other format errors
                    other => Error::from(ErrorKind::PrintfInvalidUsage(std::format!(
                        "printf formatting error: {other}"
                    ))),
                })?;

            if control_flow == ControlFlow::Break(()) {
                break;
            }
        }

        // If the format string doesn't consume any arguments, stop now; otherwise we'd reprocess
        // it forever since no arguments will ever be consumed.
        if !format_consumes_args {
            break;
        }

        // Start next batch if not exhausted
        if !format_args_wrapper.is_exhausted() {
            format_args_wrapper.start_next_batch();
        }

        if format_args.is_empty() || invalid_conversion.is_some() {
            break;
        }
    }

    match invalid_conversion {
        Some(conversion) => {
            writer.flush()?;
            Err(ErrorKind::PrintfInvalidFormatCharacter(conversion).into())
        }
        None => Ok(()),
    }
}

fn quote_printf_q(s: &str) -> String {
    // Like bash's, this escapes commas too, so the result is safe even inside a brace
    // expansion.
    let options = escape::QuoteOptions::builder()
        .preferred_mode(escape::QuoteMode::BackslashEscape)
        .quote_commas(true)
        .build();
    escape::quote(s, &options).into_owned()
}

type ParsedFormatItem = (format::FormatItem<format::EscapedChar>, bool);

/// Parses a format string into its items, up to the first conversion that doesn't exist, which
/// is returned with them.
fn parse_format_string(
    format_string: &str,
) -> Result<(Vec<ParsedFormatItem>, Option<char>), brush_core::Error> {
    let mut invalid_conversion = None;
    let format_items: Result<Vec<_>, _> = format::parse_spec_and_escape(format_string.as_bytes())
        .map(|result| match result {
            Ok(item @ format::FormatItem::Spec(format::Spec::QuotedString { .. })) => {
                Ok((item, true))
            }
            Ok(item) => Ok((item, false)),
            // Fixed q/Q modifiers are deliberately ignored; dynamic modifiers remain unsupported
            // until uucore exposes quoted-string metadata.
            Err(format::FormatError::SpecError(spec, span))
                if matches!(spec.last(), Some(b'q' | b'Q'))
                    && !spec.contains(&b'*')
                    && !spec.contains(&b'$') =>
            {
                let mut bare_q: &[u8] = b"q";
                let item = format::Spec::parse(&mut bare_q)
                    .map(format::FormatItem::Spec)
                    .map_err(|spec| format::FormatError::SpecError(spec.to_vec(), span))?;
                Ok((item, !spec.contains(&b'#')))
            }
            Err(error) => Err(error),
        })
        .map_while(|result| match result {
            Err(format::FormatError::SpecError(spec, _)) => {
                invalid_conversion = spec.last().map(|byte| char::from(*byte));
                None
            }
            other => Some(other),
        })
        .collect();

    // Observe any errors we encountered along the way.
    let format_items = format_items
        .map_err(|e| ErrorKind::PrintfInvalidUsage(format!("printf parsing error: {e}")))?;

    Ok((format_items, invalid_conversion))
}

#[cfg(test)]
#[expect(clippy::panic_in_result_fn)]
mod tests {
    use super::*;
    use anyhow::Result;

    fn sprintf_via_uucore(
        format_string: &str,
        args: impl Iterator<Item = impl Into<OsString>>,
    ) -> Result<String> {
        let mut result = vec![];
        format_via_uucore(format_string, args, &mut result)?;

        Ok(String::from_utf8(result)?)
    }

    #[test]
    fn test_basic_sprintf() -> Result<()> {
        assert_eq!(sprintf_via_uucore("%s", std::iter::once(&"xyz"))?, "xyz");
        assert_eq!(sprintf_via_uucore(r"%d\n", std::iter::once(&"1"))?, "1\n");

        Ok(())
    }

    #[test]
    fn test_sprintf_without_args() -> Result<()> {
        let empty: [&str; 0] = [];

        assert_eq!(sprintf_via_uucore("xyz", empty.iter())?, "xyz");
        assert_eq!(sprintf_via_uucore("%s|", empty.iter())?, "|");

        Ok(())
    }

    #[test]
    fn test_sprintf_with_cycles() -> Result<()> {
        assert_eq!(sprintf_via_uucore("%s|", ["x", "y"].iter())?, "x|y|");

        Ok(())
    }
}
