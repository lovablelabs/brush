use crate::tokenizer;

/// Represents an error that occurred while parsing tokens.
#[derive(thiserror::Error, Debug)]
#[non_exhaustive]
pub enum ParseError {
    /// A parsing error occurred near the given position, at the given token.
    #[error("syntax error near unexpected token `{}' at line {} col {}", .1, .0.line, .0.column)]
    ParsingNear(crate::SourcePosition, String),

    /// A parsing error occurred at the end of the input.
    #[error("syntax error at end of input")]
    ParsingAtEndOfInput,

    /// The input ended with a command still open, as bash reports it: the line the
    /// input ends at, and the innermost compound command left open with its line.
    #[error("line {line}: syntax error: unexpected end of file{}", .command.as_ref().map_or_else(String::new, |(word, line)| std::format!(" from `{word}' command on line {line}")))]
    UnexpectedEndOfFile {
        /// The line the input ends at.
        line: usize,
        /// The word that opens the innermost open compound command, and its line.
        command: Option<(String, usize)>,
    },

    /// The input ended inside parentheses that were opened on the given line: those of
    /// an arithmetic command, a compound assignment or a process substitution.
    #[error("line {0}: unexpected EOF while looking for matching `)'")]
    UnmatchedParenthesis(usize),

    /// An error occurred while tokenizing the input stream.
    #[error("{} (detected near {})", .inner, .position.as_ref().map_or_else(|| String::from("<unknown position>"), |p| std::format!("line {} col {}", p.line, p.column)))]
    Tokenizing {
        /// The inner error.
        inner: tokenizer::TokenizerError,
        /// Optionally provides the position of the error.
        position: Option<crate::SourcePosition>,
    },
}

#[cfg(feature = "diagnostics")]
#[allow(clippy::cast_sign_loss)]
#[allow(unused)] // Workaround unused warnings in nightly versions of the compiler
pub mod miette {
    use super::ParseError;
    use miette::SourceOffset;

    impl ParseError {
        /// Convert the original error to one miette can pretty print
        pub fn to_pretty_error(self, input: impl Into<String>) -> PrettyError {
            let input = input.into();
            let location = match self {
                Self::ParsingNear(ref pos, _) => {
                    Some(SourceOffset::from_location(&input, pos.line, pos.column))
                }
                Self::Tokenizing { ref position, .. } => position
                    .as_ref()
                    .map(|p| SourceOffset::from_location(&input, p.line, p.column)),
                Self::ParsingAtEndOfInput
                | Self::UnexpectedEndOfFile { .. }
                | Self::UnmatchedParenthesis(_) => {
                    Some(SourceOffset::from_location(&input, usize::MAX, usize::MAX))
                }
            };

            PrettyError {
                cause: self,
                input,
                location,
            }
        }
    }

    /// Represents an error that occurred while parsing tokens.
    #[derive(thiserror::Error, Debug, miette::Diagnostic)]
    #[error("Cannot parse the input script")]
    pub struct PrettyError {
        cause: ParseError,
        #[source_code]
        input: String,
        #[label("{cause}")]
        location: Option<SourceOffset>,
    }
}

/// Represents a parsing error with its location information
#[derive(Debug, thiserror::Error)]
#[error(transparent)]
pub struct ParseErrorLocation {
    #[from]
    inner: peg::error::ParseError<peg::str::LineCol>,
}

/// Represents an error that occurred while parsing a word.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum WordParseError {
    /// An error occurred while parsing an arithmetic expression.
    #[error("failed to parse arithmetic expression")]
    ArithmeticExpression(ParseErrorLocation),

    /// An error occurred while parsing a shell pattern.
    #[error("failed to parse pattern")]
    Pattern(ParseErrorLocation),

    /// An error occurred while parsing a prompt string.
    #[error("failed to parse prompt string")]
    Prompt(ParseErrorLocation),

    /// An error occurred while parsing a parameter.
    #[error("failed to parse parameter '{0}'")]
    Parameter(String, ParseErrorLocation),

    /// An error occurred while parsing for brace expansion.
    #[error("failed to parse for brace expansion: '{0}'")]
    BraceExpansion(String, ParseErrorLocation),

    /// An error occurred while parsing a word.
    #[error("failed to parse word '{0}'")]
    Word(String, ParseErrorLocation),
}

/// Represents an error that occurred while parsing a (non-extended) test command.
#[derive(Debug, thiserror::Error)]
#[error(transparent)]
pub struct TestCommandParseError(#[from] peg::error::ParseError<usize>);

/// Represents an error that occurred while parsing a key-binding specification.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum BindingParseError {
    /// An unknown error occurred while parsing a key-binding specification.
    #[error("unknown error while parsing key-binding: '{0}'")]
    Unknown(String),

    /// A key code was missing from the key-binding specification.
    #[error("missing key code in key-binding")]
    MissingKeyCode,
}

pub(crate) fn convert_peg_parse_error(
    err: &peg::error::ParseError<usize>,
    tokens: &[crate::Token],
) -> ParseError {
    let approx_token_index = err.location;

    // A closing word that closes nothing is the error if it comes first: the parser may
    // have read on past it.
    let token_index = unmatched_closing_word(tokens)
        .filter(|index| *index <= approx_token_index)
        .unwrap_or(approx_token_index);

    if let Some(token) = tokens.get(token_index) {
        let text = match token.to_str() {
            "\n" => "newline",
            text => text,
        };
        ParseError::ParsingNear((*token.location().start).clone(), text.to_owned())
    } else {
        ParseError::ParsingAtEndOfInput
    }
}

/// Returns the index of the first `fi`, `done`, `esac` or `}` that starts a command and
/// closes nothing.
///
/// The parser reports such input as ending too early or fails after the word; bash names
/// the word, which is what tells the writer of the script where it went wrong.
fn unmatched_closing_word(tokens: &[crate::Token]) -> Option<usize> {
    // How many `if`, `do`, `case` and `{` are open.
    let mut open = [0usize; 4];
    let mut starts_command = true;
    for (index, token) in tokens.iter().enumerate() {
        let text = token.to_str();
        if starts_command || matches!(text, "do" | "{") {
            let (kind, opens) = match text {
                "if" => (0, true),
                "fi" => (0, false),
                "do" => (1, true),
                "done" => (1, false),
                "case" => (2, true),
                "esac" => (2, false),
                "{" => (3, true),
                "}" => (3, false),
                _ => (usize::MAX, false),
            };
            if let Some(count) = open.get_mut(kind) {
                if opens {
                    *count += 1;
                } else if *count == 0 {
                    return Some(index);
                } else {
                    *count -= 1;
                }
            }
        }
        starts_command = matches!(
            text,
            ";" | "\n"
                | "&&"
                | "||"
                | "|"
                | "&"
                | "("
                | ")"
                | ";;"
                | "!"
                | "{"
                | "}"
                | "then"
                | "else"
                | "elif"
                | "do"
                | "done"
                | "fi"
                | "esac"
        );
    }
    None
}
