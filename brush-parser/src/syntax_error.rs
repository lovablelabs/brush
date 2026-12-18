//! Finds the syntax error in a script the way bash reports it.
//!
//! bash reads a script one token at a time and reports the first token that cannot
//! follow what it has read, or the end of the input when a command is still open. The
//! grammar here is the one bash reads, without building anything: it walks the tokens
//! until one cannot follow, and says which and why.

use crate::error::ParseError;
use crate::tokenizer::{Token, TokenEndReason, Tokenizer};
use crate::{ParserOptions, SourcePosition};

/// Returns the error bash reports for a script that failed to parse with `error`, or
/// `error` itself when reading the script as bash does finds nothing else to say.
///
/// # Arguments
///
/// * `input` - The script.
/// * `options` - The options the script was parsed with.
/// * `error` - The error the parser reported.
pub fn refine_syntax_error(input: &str, options: &ParserOptions, error: ParseError) -> ParseError {
    let lexed = lex(input, options);
    let mut reader = Reader {
        tokens: &lexed.tokens,
        position: 0,
        complete: lexed.complete,
        open: Vec::new(),
    };
    match reader.program() {
        // An input that ends in a line continuation has no newline to stumble on: more
        // input continues its last line.
        Err(Stop::Unexpected(index))
            if index >= lexed.tokens.len() && ends_in_line_continuation(input) =>
        {
            error
        }
        Err(Stop::Unexpected(index)) => reader.unexpected(index),
        Err(Stop::Unmatched(line)) => ParseError::UnmatchedParenthesis(line),
        Err(Stop::EndOfInput) => {
            let line = input.lines().count() + 1;
            ParseError::UnexpectedEndOfFile {
                line,
                command: reader.open.last().cloned(),
            }
        }
        // The script reads well, or the tokenizer stopped before anything was wrong.
        Ok(()) | Err(Stop::Unknown) => error,
    }
}

/// The tokens of a script, and whether they reach its end: they don't when the
/// tokenizer gave up on the way.
struct Lexed {
    tokens: Vec<Token>,
    complete: bool,
}

fn lex(input: &str, options: &ParserOptions) -> Lexed {
    let mut reader = std::io::BufReader::new(input.as_bytes());
    let mut tokenizer = Tokenizer::new(&mut reader, &options.tokenizer_options());
    let mut tokens = vec![];
    loop {
        match tokenizer.next_token() {
            Ok(result) => {
                let reason = result.reason;
                if let Some(token) = result.token {
                    tokens.push(token);
                }
                if matches!(reason, TokenEndReason::EndOfInput) {
                    return Lexed {
                        tokens,
                        complete: true,
                    };
                }
            }
            Err(_) => {
                return Lexed {
                    tokens,
                    complete: false,
                };
            }
        }
    }
}

/// Why reading stopped.
enum Stop {
    /// The token at this index cannot follow the ones before it. The index one past the
    /// last token stands for the newline bash reads at the end of the input.
    Unexpected(usize),
    /// The input ended with a command still open.
    EndOfInput,
    /// The input ended inside parentheses opened on this line.
    Unmatched(usize),
    /// Nothing certain: the tokens end where the tokenizer gave up, or at a construct
    /// this reader doesn't judge.
    Unknown,
}

type Read = Result<(), Stop>;

/// What is at the reader's position.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Next<'a> {
    Word(&'a str),
    Operator(&'a str),
    Newline,
    End,
}

const REDIRECTIONS: [&str; 12] = [
    "<", ">", ">>", "<<", "<<-", "<<<", "<&", ">&", "<>", ">|", "&>", "&>>",
];

/// The words that end a part of a compound command, and so cannot start a command.
const CLOSING_WORDS: [&str; 8] = ["then", "else", "elif", "fi", "do", "done", "esac", "}"];

/// The builtins whose arguments may be compound assignments: `name=(...)`.
const ASSIGNMENT_BUILTINS: [&str; 5] = ["declare", "typeset", "local", "export", "readonly"];

struct Reader<'a> {
    tokens: &'a [Token],
    position: usize,
    /// Whether the tokens reach the end of the script.
    complete: bool,
    /// The compound commands being read, innermost last: the word that opens each, and
    /// its line.
    open: Vec<(String, usize)>,
}

impl<'a> Reader<'a> {
    fn at(&self, index: usize) -> Next<'a> {
        match self.tokens.get(index) {
            Some(Token::Operator(text, _)) if text == "\n" => Next::Newline,
            Some(Token::Operator(text, _)) => Next::Operator(text),
            Some(Token::Word(text, _)) => Next::Word(text),
            // bash reads a newline at the end of an input that doesn't end in one.
            None if index == self.tokens.len()
                && !matches!(self.tokens.last(), Some(Token::Operator(text, _)) if text == "\n") =>
            {
                Next::Newline
            }
            None => Next::End,
        }
    }

    fn next(&self) -> Next<'a> {
        self.at(self.position)
    }

    fn advance(&mut self) {
        self.position += 1;
    }

    /// Stops reading at the current position, which holds what cannot follow.
    fn stop(&self) -> Stop {
        if self.position >= self.tokens.len() && !self.complete {
            return Stop::Unknown;
        }
        match self.next() {
            Next::End => Stop::EndOfInput,
            _ => Stop::Unexpected(self.position),
        }
    }

    /// Whether the token at `index` starts right where the one before it ends.
    fn touches_previous(&self, index: usize) -> bool {
        match (
            index.checked_sub(1).and_then(|i| self.tokens.get(i)),
            self.tokens.get(index),
        ) {
            (Some(previous), Some(token)) => {
                previous.location().end.byte_offset == token.location().start.byte_offset
            }
            _ => false,
        }
    }

    fn line_of(&self, index: usize) -> usize {
        self.tokens
            .get(index)
            .or_else(|| self.tokens.last())
            .map_or(1, |token| token.location().start.line)
    }

    fn unexpected(&self, index: usize) -> ParseError {
        match self.tokens.get(index) {
            Some(token) => {
                let text = match token.to_str() {
                    "\n" => "newline",
                    text => text,
                };
                ParseError::ParsingNear((*token.location().start).clone(), text.to_owned())
            }
            None => {
                let position = self.tokens.last().map_or_else(
                    || SourcePosition {
                        byte_offset: 0,
                        line: 1,
                        column: 1,
                    },
                    |token| (*token.location().end).clone(),
                );
                ParseError::ParsingNear(position, "newline".to_owned())
            }
        }
    }

    fn skip_newlines(&mut self) {
        while self.next() == Next::Newline {
            self.advance();
        }
    }

    fn expect_word(&mut self, word: &str) -> Read {
        if self.next() == Next::Word(word) {
            self.advance();
            Ok(())
        } else {
            Err(self.stop())
        }
    }

    fn expect_operator(&mut self, operator: &str) -> Read {
        if self.next() == Next::Operator(operator) {
            self.advance();
            Ok(())
        } else {
            Err(self.stop())
        }
    }

    fn expect_any_word(&mut self) -> Read {
        if matches!(self.next(), Next::Word(_)) {
            self.advance();
            Ok(())
        } else {
            Err(self.stop())
        }
    }

    fn program(&mut self) -> Read {
        loop {
            self.skip_newlines();
            if self.next() == Next::End {
                return if self.complete {
                    Ok(())
                } else {
                    Err(Stop::Unknown)
                };
            }
            self.list()?;
            match self.next() {
                Next::Newline | Next::End => (),
                _ => return Err(self.stop()),
            }
        }
    }

    /// Reads the commands of one line: pipelines joined by `&&`, `||`, `;` and `&`.
    fn list(&mut self) -> Read {
        self.and_or()?;
        while matches!(self.next(), Next::Operator(";" | "&")) {
            self.advance();
            if matches!(self.next(), Next::Newline | Next::End) {
                break;
            }
            self.and_or()?;
        }
        Ok(())
    }

    fn and_or(&mut self) -> Read {
        self.pipeline()?;
        while matches!(self.next(), Next::Operator("&&" | "||")) {
            self.advance();
            self.skip_newlines();
            self.pipeline()?;
        }
        Ok(())
    }

    fn pipeline(&mut self) -> Read {
        let mut prefixed = false;
        loop {
            match self.next() {
                Next::Word("!") => self.advance(),
                Next::Word("time") => {
                    self.advance();
                    if self.next() == Next::Word("-p") {
                        self.advance();
                    }
                }
                _ => break,
            }
            prefixed = true;
        }
        // `!` and `time` may stand alone.
        if prefixed
            && matches!(
                self.next(),
                Next::Newline | Next::End | Next::Operator(";" | "&")
            )
        {
            return Ok(());
        }
        self.command()?;
        while matches!(self.next(), Next::Operator("|" | "|&")) {
            self.advance();
            self.skip_newlines();
            self.command()?;
        }
        Ok(())
    }

    fn command(&mut self) -> Read {
        match self.next() {
            Next::Operator("(") => {
                if self.at(self.position + 1) == Next::Operator("(")
                    && self.touches_previous(self.position + 1)
                {
                    self.balanced_parentheses()?;
                } else {
                    self.open("(");
                    self.advance();
                    self.compound_list(&[], &[")"])?;
                    self.expect_operator(")")?;
                    self.open.pop();
                }
                self.redirections()
            }
            Next::Operator(operator) if REDIRECTIONS.contains(&operator) => self.simple_command(),
            Next::Word(word) => match word {
                "if" => {
                    self.open("if");
                    self.advance();
                    self.compound_list(&["then"], &[])?;
                    self.expect_word("then")?;
                    self.compound_list(&["elif", "else", "fi"], &[])?;
                    while self.next() == Next::Word("elif") {
                        self.advance();
                        self.compound_list(&["then"], &[])?;
                        self.expect_word("then")?;
                        self.compound_list(&["elif", "else", "fi"], &[])?;
                    }
                    if self.next() == Next::Word("else") {
                        self.advance();
                        self.compound_list(&["fi"], &[])?;
                    }
                    self.expect_word("fi")?;
                    self.open.pop();
                    self.redirections()
                }
                "while" | "until" => {
                    self.open(word);
                    self.advance();
                    self.compound_list(&["do"], &[])?;
                    self.do_group()?;
                    self.open.pop();
                    self.redirections()
                }
                "for" | "select" => {
                    self.open(word);
                    self.advance();
                    self.for_header()?;
                    if self.next() == Next::Word("{") {
                        self.brace_group()?;
                    } else {
                        self.do_group()?;
                    }
                    self.open.pop();
                    self.redirections()
                }
                "case" => {
                    self.open("case");
                    self.advance();
                    self.case_clauses()?;
                    self.open.pop();
                    self.redirections()
                }
                "{" => {
                    self.brace_group()?;
                    self.redirections()
                }
                "[[" => {
                    self.advance();
                    loop {
                        match self.next() {
                            Next::Word("]]") => break,
                            // bash words what is wrong inside `[[ ]]` in its own ways.
                            Next::End => return Err(Stop::Unknown),
                            _ => self.advance(),
                        }
                    }
                    self.advance();
                    self.redirections()
                }
                "function" => {
                    self.advance();
                    self.expect_any_word()?;
                    if self.next() == Next::Operator("(") {
                        self.advance();
                        self.expect_operator(")")?;
                    }
                    self.skip_newlines();
                    self.function_body()
                }
                "coproc" => {
                    self.advance();
                    // A name may come before a compound command.
                    if matches!(self.next(), Next::Word(_))
                        && self.starts_compound(self.position + 1)
                        && !self.starts_compound(self.position)
                    {
                        self.advance();
                    }
                    self.command()
                }
                word if CLOSING_WORDS.contains(&word) => Err(self.stop()),
                _ => self.simple_command(),
            },
            _ => Err(self.stop()),
        }
    }

    fn open(&mut self, word: &str) {
        self.open
            .push((word.to_owned(), self.line_of(self.position)));
    }

    /// Whether the token at `index` starts a compound command.
    fn starts_compound(&self, index: usize) -> bool {
        match self.at(index) {
            Next::Operator("(") => true,
            Next::Word(word) => matches!(
                word,
                "{" | "if" | "while" | "until" | "for" | "select" | "case" | "[["
            ),
            _ => false,
        }
    }

    fn function_body(&mut self) -> Read {
        if self.starts_compound(self.position) {
            self.command()
        } else {
            Err(self.stop())
        }
    }

    fn brace_group(&mut self) -> Read {
        self.open("{");
        self.advance();
        self.compound_list(&["}"], &[])?;
        self.expect_word("}")?;
        self.open.pop();
        Ok(())
    }

    fn do_group(&mut self) -> Read {
        self.expect_word("do")?;
        self.compound_list(&["done"], &[])?;
        self.expect_word("done")
    }

    /// Reads what follows `for` or `select`, up to the loop's body.
    fn for_header(&mut self) -> Read {
        if self.next() == Next::Operator("(") {
            // An arithmetic `for ((...))`.
            self.balanced_parentheses()?;
            if self.next() == Next::Operator(";") {
                self.advance();
            }
            self.skip_newlines();
            return Ok(());
        }
        self.expect_any_word()?;
        self.skip_newlines();
        if self.next() == Next::Word("in") {
            self.advance();
            while matches!(self.next(), Next::Word(_)) {
                self.advance();
            }
            match self.next() {
                Next::Operator(";") | Next::Newline => self.advance(),
                _ => return Err(self.stop()),
            }
        } else if self.next() == Next::Operator(";") {
            self.advance();
        }
        self.skip_newlines();
        Ok(())
    }

    fn case_clauses(&mut self) -> Read {
        self.expect_any_word()?;
        self.skip_newlines();
        self.expect_word("in")?;
        loop {
            self.skip_newlines();
            if self.next() == Next::Word("esac") {
                self.advance();
                return Ok(());
            }
            if self.next() == Next::Operator("(") {
                self.advance();
            }
            self.expect_any_word()?;
            while self.next() == Next::Operator("|") {
                self.advance();
                self.expect_any_word()?;
            }
            self.expect_operator(")")?;
            self.skip_newlines();
            let ends_clause = |next: Next<'_>| {
                matches!(
                    next,
                    Next::Operator(";;" | ";&" | ";;&") | Next::Word("esac")
                )
            };
            if !ends_clause(self.next()) {
                self.compound_list(&["esac"], &[";;", ";&", ";;&"])?;
            }
            if matches!(self.next(), Next::Operator(";;" | ";&" | ";;&")) {
                self.advance();
            }
        }
    }

    /// Reads the commands inside a compound command, up to one of the words or operators
    /// that end them. There must be at least one command.
    fn compound_list(&mut self, words: &[&str], operators: &[&str]) -> Read {
        let ends = |next: Next<'_>| match next {
            Next::Word(word) => words.contains(&word),
            Next::Operator(operator) => operators.contains(&operator),
            Next::Newline | Next::End => false,
        };
        self.skip_newlines();
        if ends(self.next()) {
            return Err(self.stop());
        }
        loop {
            self.and_or()?;
            match self.next() {
                Next::Operator(";" | "&") => {
                    self.advance();
                    self.skip_newlines();
                }
                Next::Newline => self.skip_newlines(),
                _ => return Ok(()),
            }
            if ends(self.next()) {
                return Ok(());
            }
        }
    }

    fn simple_command(&mut self) -> Read {
        let mut parts = 0usize;
        let mut has_command_word = false;
        let mut takes_assignments = true;
        loop {
            match self.next() {
                Next::Operator("<" | ">")
                    if self.at(self.position + 1) == Next::Operator("(")
                        && self.touches_previous(self.position + 1) =>
                {
                    // A process substitution.
                    self.advance();
                    self.balanced_parentheses()?;
                }
                Next::Operator(operator) if REDIRECTIONS.contains(&operator) => {
                    self.redirection()?;
                }
                Next::Word(word) => {
                    let assigns = is_assignment(word);
                    self.advance();
                    if assigns
                        && takes_assignments
                        && word.ends_with('=')
                        && self.next() == Next::Operator("(")
                        && self.touches_previous(self.position)
                    {
                        // A compound assignment: `name=(...)`.
                        self.balanced_parentheses()?;
                    } else if !has_command_word && !assigns {
                        has_command_word = true;
                        takes_assignments = ASSIGNMENT_BUILTINS.contains(&word);
                        if parts == 0 && self.next() == Next::Operator("(") {
                            // A function definition: `name ( )` and a compound command.
                            self.advance();
                            self.expect_operator(")")?;
                            self.skip_newlines();
                            return self.function_body();
                        }
                    }
                }
                _ => break,
            }
            parts += 1;
        }
        if parts == 0 {
            return Err(self.stop());
        }
        Ok(())
    }

    fn redirections(&mut self) -> Read {
        loop {
            match self.next() {
                Next::Operator(operator) if REDIRECTIONS.contains(&operator) => {
                    self.redirection()?;
                }
                // A file descriptor number right before a redirection.
                Next::Word(word)
                    if is_descriptor(word)
                        && matches!(self.at(self.position + 1), Next::Operator(operator) if REDIRECTIONS.contains(&operator))
                        && self.touches_previous(self.position + 1) =>
                {
                    self.advance();
                }
                _ => return Ok(()),
            }
        }
    }

    fn redirection(&mut self) -> Read {
        let here_document = matches!(self.next(), Next::Operator("<<" | "<<-"));
        self.advance();
        // An input that ends at `<<` may go on with the tag: the parser says how it ends.
        if here_document && matches!(self.next(), Next::Newline | Next::End) {
            return Err(Stop::Unknown);
        }
        if matches!(self.next(), Next::Operator("<" | ">"))
            && self.at(self.position + 1) == Next::Operator("(")
            && self.touches_previous(self.position + 1)
        {
            // The target is a process substitution.
            self.advance();
            return self.balanced_parentheses();
        }
        self.expect_any_word()?;
        if here_document {
            // The body and the tag that ends it follow the tag as words.
            for _ in 0..2 {
                if !matches!(self.next(), Next::Word(_)) {
                    return Err(Stop::Unknown);
                }
                self.advance();
            }
        }
        Ok(())
    }

    /// Reads from an opening parenthesis to the one that closes it.
    fn balanced_parentheses(&mut self) -> Read {
        let mut depth = 0usize;
        let line = self.line_of(self.position);
        loop {
            match self.next() {
                Next::Operator("(") => depth += 1,
                Next::Operator(")") => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        self.advance();
                        return Ok(());
                    }
                }
                Next::End if self.complete => return Err(Stop::Unmatched(line)),
                Next::End => return Err(Stop::Unknown),
                _ => (),
            }
            self.advance();
        }
    }
}

/// Whether the input ends with a backslash that continues its last line.
fn ends_in_line_continuation(input: &str) -> bool {
    let line = input.strip_suffix('\n').unwrap_or(input);
    let backslashes = line.len() - line.trim_end_matches('\\').len();
    backslashes % 2 == 1
}

/// Whether a word is an assignment: `name=value`, `name+=value` or `name[index]=value`.
fn is_assignment(word: &str) -> bool {
    let Some((name, _)) = word.split_once('=') else {
        return false;
    };
    let name = name.strip_suffix('+').unwrap_or(name);
    let name = match name.split_once('[') {
        Some((name, index)) if index.ends_with(']') => name,
        Some(_) => return false,
        None => name,
    };
    !name.is_empty()
        && !name.starts_with(|c: char| c.is_ascii_digit())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Whether a word names a file descriptor in front of a redirection: `2` or `{name}`.
fn is_descriptor(word: &str) -> bool {
    word.chars().all(|c| c.is_ascii_digit()) || (word.starts_with('{') && word.ends_with('}'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn told(input: &str) -> String {
        let options = ParserOptions::default();
        match refine_syntax_error(input, &options, ParseError::ParsingAtEndOfInput) {
            ParseError::ParsingNear(position, token) => {
                format!("line {}: unexpected `{token}'", position.line)
            }
            ParseError::UnexpectedEndOfFile { line, command } => match command {
                Some((word, at)) => format!("line {line}: end of file from `{word}' on line {at}"),
                None => format!("line {line}: end of file"),
            },
            _ => "nothing".to_owned(),
        }
    }

    #[test]
    fn names_the_first_token_that_cannot_follow() {
        let cases = [
            ("echo a(b)", "line 1: unexpected `('"),
            ("echo ok\necho a(b) 'c\nd' e", "line 2: unexpected `('"),
            ("echo a(b) 'c", "line 1: unexpected `('"),
            ("if then", "line 1: unexpected `then'"),
            ("echo a; do", "line 1: unexpected `do'"),
            ("echo a; }", "line 1: unexpected `}'"),
            ("echo a ) b", "line 1: unexpected `)'"),
            ("echo a >", "line 1: unexpected `newline'"),
            ("echo a >> >> b", "line 1: unexpected `>>'"),
            ("echo a && && b", "line 1: unexpected `&&'"),
            ("; echo a", "line 1: unexpected `;'"),
            ("echo a ;;", "line 1: unexpected `;;'"),
            ("x=(1 2) y(3)", "line 1: unexpected `('"),
            ("foo() bar", "line 1: unexpected `bar'"),
            (
                "case x in x) echo ;; esac esac",
                "line 1: unexpected `esac'",
            ),
            (
                "for x in a; do echo; done done",
                "line 1: unexpected `done'",
            ),
        ];
        for (input, want) in cases {
            assert_eq!(told(input), want, "input: {input}");
        }
    }

    #[test]
    fn names_the_command_the_input_ends_in() {
        let cases = [
            ("echo a |", "line 2: end of file"),
            ("echo a &&", "line 2: end of file"),
            ("{ echo a", "line 2: end of file from `{' on line 1"),
            ("( echo a", "line 2: end of file from `(' on line 1"),
            ("f() {\n  echo a", "line 3: end of file from `{' on line 1"),
            ("if true; then", "line 2: end of file from `if' on line 1"),
            (
                "while true; do echo",
                "line 2: end of file from `while' on line 1",
            ),
            (
                "case x in\n x) echo ;;\n",
                "line 3: end of file from `case' on line 1",
            ),
        ];
        for (input, want) in cases {
            assert_eq!(told(input), want, "input: {input}");
        }
    }

    #[test]
    fn says_nothing_about_what_bash_reads() {
        let scripts = [
            "echo a; echo b &\nwait",
            "x=(1 2) y+=(3); declare -a z=(4 5)",
            "cat <(echo a) > >(cat) 2>&1 <<EOF\nbody\nEOF",
            "f() { :; }; function g { :; }; h() ( : ) > /dev/null",
            "case x in (a) ;; b|c) echo ;& *) ;;& esac",
            "for ((i=0;i<1;i++)); do :; done; for x; do :; done; for x in a b\ndo :; done",
            "if a; then b; elif c; then d; else e; fi | cat && ! time -p g",
            "[[ a == b && ( c < d ) ]] || (( 1 + 2 ))",
            "echo 'unterminated",
            "cat <<",
            "cat <\\\n",
            "case x in\n  a | \\\n",
        ];
        for script in scripts {
            assert_eq!(told(script), "nothing", "script: {script}");
        }
    }
}
