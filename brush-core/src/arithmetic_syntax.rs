//! Describes the syntax error in an arithmetic expression the way bash words it.
//!
//! bash evaluates an expression while it reads it, one token at a time, and reports
//! the first thing that goes wrong together with the text from the last token it read
//! to the end of the expression. This module reads an expression the same way, without
//! evaluating it, to find that message and that text.

/// What bash reports for an arithmetic expression it cannot read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SyntaxError {
    /// The expression as bash shows it: without leading whitespace, and cut after a
    /// number that isn't one.
    pub expression: String,
    /// The message.
    pub message: &'static str,
    /// The text from the last token read to the end of the shown expression.
    pub token: String,
}

/// Returns the syntax error bash reports for `expression`, or `None` if reading it the
/// way bash does finds none.
pub(crate) fn describe(expression: &str) -> Option<SyntaxError> {
    let mut reader = Reader::new(expression);
    match reader.read_expression() {
        Ok(()) => None,
        Err(failure) => Some(failure.into_error(expression)),
    }
}

const OPERAND_EXPECTED: &str = "arithmetic syntax error: operand expected";
const INVALID_OPERATOR: &str = "arithmetic syntax error: invalid arithmetic operator";
const SYNTAX_ERROR_IN_EXPRESSION: &str = "arithmetic syntax error in expression";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Token {
    End,
    Number,
    Name,
    /// An operator of one character, or a character that is no operator.
    Char(u8),
    EqEq,
    NotEq,
    LessEq,
    GreaterEq,
    And,
    Or,
    ShiftLeft,
    ShiftRight,
    OpAssign,
    Power,
    PreInc,
    PreDec,
    PostInc,
    PostDec,
}

impl Token {
    /// Whether the token is an operator of one character.
    const fn is_single_operator(self) -> bool {
        matches!(
            self,
            Self::Char(
                b'!' | b'>'
                    | b'<'
                    | b'|'
                    | b'^'
                    | b'&'
                    | b'*'
                    | b'/'
                    | b'%'
                    | b'+'
                    | b'-'
                    | b'('
                    | b')'
                    | b'~'
                    | b'?'
                    | b':'
                    | b','
                    | b'='
            )
        )
    }

    /// Whether the token is an operator of more than one character.
    const fn is_multi_operator(self) -> bool {
        matches!(
            self,
            Self::EqEq
                | Self::NotEq
                | Self::LessEq
                | Self::GreaterEq
                | Self::And
                | Self::Or
                | Self::ShiftLeft
                | Self::ShiftRight
                | Self::OpAssign
                | Self::Power
                | Self::PreInc
                | Self::PreDec
                | Self::PostInc
                | Self::PostDec
        )
    }
}

/// A failure to read an expression.
#[derive(Debug)]
struct Failure {
    message: &'static str,
    /// Where the last token read starts.
    token_start: usize,
    /// Where the shown expression ends, when it is cut short.
    cut: Option<usize>,
    /// The error of an array subscript, which bash reports as an expression of its own.
    nested: Option<SyntaxError>,
}

impl Failure {
    fn into_error(self, expression: &str) -> SyntaxError {
        if let Some(nested) = self.nested {
            return nested;
        }
        let end = self.cut.unwrap_or(expression.len());
        let shown = expression.get(..end).unwrap_or(expression);
        let token = shown.get(self.token_start..).unwrap_or_default();
        SyntaxError {
            expression: shown.trim_start_matches([' ', '\t']).to_owned(),
            message: self.message,
            token: token.to_owned(),
        }
    }
}

/// The state that reading one token ahead saves and puts back.
#[derive(Clone, Copy)]
struct Saved {
    current: Token,
    last: Token,
    position: usize,
    token_start: usize,
}

struct Reader<'a> {
    text: &'a [u8],
    source: &'a str,
    /// Where the next token is read from.
    position: usize,
    /// Where the last token read starts.
    token_start: usize,
    current: Token,
    last: Token,
    /// Above zero while reading ahead, when nothing is evaluated.
    looking_ahead: u32,
}

type Read = Result<(), Failure>;

const fn is_blank(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\n')
}

const fn starts_name(c: u8) -> bool {
    c.is_ascii_alphabetic() || c == b'_'
}

const fn continues_name(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_'
}

impl<'a> Reader<'a> {
    fn new(source: &'a str) -> Self {
        Self {
            text: source.as_bytes(),
            source,
            position: 0,
            token_start: 0,
            current: Token::End,
            last: Token::End,
            looking_ahead: 0,
        }
    }

    fn byte(&self, index: usize) -> u8 {
        self.text.get(index).copied().unwrap_or(0)
    }

    fn fail(&self, message: &'static str) -> Failure {
        Failure {
            message,
            token_start: self.token_start,
            cut: None,
            nested: None,
        }
    }

    const fn save(&self) -> Saved {
        Saved {
            current: self.current,
            last: self.last,
            position: self.position,
            token_start: self.token_start,
        }
    }

    const fn restore(&mut self, saved: Saved) {
        self.current = saved.current;
        self.last = saved.last;
        self.position = saved.position;
        self.token_start = saved.token_start;
    }

    fn read_expression(&mut self) -> Read {
        if self.text.iter().all(|c| is_blank(*c)) {
            return Ok(());
        }
        self.read_token()?;
        self.comma()?;
        if self.current != Token::End {
            return Err(self.fail(SYNTAX_ERROR_IN_EXPRESSION));
        }
        Ok(())
    }

    fn read_token(&mut self) -> Read {
        let mut cp = self.position;
        while is_blank(self.byte(cp)) {
            cp += 1;
        }
        let c = self.byte(cp);
        if c == 0 {
            // The end of the expression leaves the last token's start where it was.
            self.last = self.current;
            self.current = Token::End;
            self.position = cp;
            return Ok(());
        }
        self.token_start = cp;
        self.position = cp;
        cp += 1;

        if starts_name(c) {
            self.read_name(cp)
        } else if c.is_ascii_digit() {
            self.read_number(cp)
        } else {
            self.read_operator(c, cp)
        }
    }

    fn read_name(&mut self, mut cp: usize) -> Read {
        while continues_name(self.byte(cp)) {
            cp += 1;
        }
        let mut subscript = None;
        if self.byte(cp) == b'[' {
            let Some(close) = self.matching_bracket(cp) else {
                return Err(self.fail("bad array subscript"));
            };
            subscript = self.source.get(cp + 1..close);
            cp = close + 1;
        }

        // Read one token ahead: an assignment doesn't evaluate the name.
        let saved = self.save();
        self.position = cp;
        self.current = Token::Name;
        self.looking_ahead += 1;
        let ahead = self.read_token();
        self.looking_ahead -= 1;
        ahead?;
        let next = self.current;
        self.restore(saved);
        self.position = cp;

        let evaluated = self.looking_ahead == 0
            && (matches!(self.last, Token::PreInc | Token::PreDec) || next != Token::Char(b'='));
        if evaluated
            && let Some(subscript) = subscript
            && let Some(nested) = describe(subscript)
        {
            let mut failure = self.fail(nested.message);
            failure.nested = Some(nested);
            return Err(failure);
        }

        self.last = self.current;
        self.current = Token::Name;
        Ok(())
    }

    /// Returns the index of the `]` that closes the `[` at `open`.
    fn matching_bracket(&self, open: usize) -> Option<usize> {
        let mut depth = 0usize;
        for (index, c) in self.text.iter().enumerate().skip(open) {
            match c {
                b'[' => depth += 1,
                b']' => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(index);
                    }
                }
                _ => (),
            }
        }
        None
    }

    fn read_number(&mut self, mut cp: usize) -> Read {
        while {
            let c = self.byte(cp);
            c.is_ascii_alphanumeric() || matches!(c, b'#' | b'@' | b'_')
        } {
            cp += 1;
        }
        if let Some(message) = check_number(&self.text[self.token_start..cp]) {
            // bash shows the expression only up to the end of the number.
            let mut failure = self.fail(message);
            failure.cut = Some(cp);
            return Err(failure);
        }
        self.last = self.current;
        self.current = Token::Number;
        self.position = cp;
        Ok(())
    }

    fn read_operator(&mut self, c: u8, mut cp: usize) -> Read {
        let c1 = self.byte(cp);
        cp += 1;
        let token = match (c, c1) {
            (b'=', b'=') => Token::EqEq,
            (b'!', b'=') => Token::NotEq,
            (b'>', b'=') => Token::GreaterEq,
            (b'<', b'=') => Token::LessEq,
            (b'<', b'<') | (b'>', b'>') => {
                if self.byte(cp) == b'=' {
                    cp += 1;
                    Token::OpAssign
                } else if c == b'<' {
                    Token::ShiftLeft
                } else {
                    Token::ShiftRight
                }
            }
            (b'&', b'&') => Token::And,
            (b'|', b'|') => Token::Or,
            (b'*', b'*') => Token::Power,
            (b'-' | b'+', _) if c1 == c && self.current == Token::Name => {
                if c == b'-' {
                    Token::PostDec
                } else {
                    Token::PostInc
                }
            }
            (b'-' | b'+', _)
                if c1 == c
                    && self.current == Token::Number
                    && matches!(self.last, Token::PreInc | Token::PreDec) =>
            {
                return Err(self.fail(if c == b'-' {
                    "--: assignment requires lvalue"
                } else {
                    "++: assignment requires lvalue"
                }));
            }
            (b'-' | b'+', _) if c1 == c => {
                // A name after it makes this a pre-increment or pre-decrement.
                let mut xp = cp;
                while is_blank(self.byte(xp)) {
                    xp += 1;
                }
                if starts_name(self.byte(xp)) {
                    if c == b'-' {
                        Token::PreDec
                    } else {
                        Token::PreInc
                    }
                } else {
                    cp -= 1;
                    Token::Char(c)
                }
            }
            (b'*' | b'/' | b'%' | b'+' | b'-' | b'&' | b'^' | b'|', b'=') => Token::OpAssign,
            _ => {
                cp -= 1;
                if !Token::Char(c).is_single_operator() {
                    let message = if self.current == Token::End
                        || self.current.is_single_operator()
                        || self.current.is_multi_operator()
                    {
                        OPERAND_EXPECTED
                    } else {
                        INVALID_OPERATOR
                    };
                    return Err(self.fail(message));
                }
                Token::Char(c)
            }
        };
        self.last = self.current;
        self.current = token;
        self.position = cp;
        Ok(())
    }

    fn comma(&mut self) -> Read {
        self.assignment()?;
        while self.current == Token::Char(b',') {
            self.read_token()?;
            self.assignment()?;
        }
        Ok(())
    }

    fn assignment(&mut self) -> Read {
        self.conditional()?;
        if matches!(self.current, Token::Char(b'=') | Token::OpAssign) {
            if self.last != Token::Name {
                return Err(self.fail("attempted assignment to non-variable"));
            }
            self.read_token()?;
            self.assignment()?;
        }
        Ok(())
    }

    fn conditional(&mut self) -> Read {
        self.binary(0)?;
        if self.current == Token::Char(b'?') {
            self.read_token()?;
            if matches!(self.current, Token::End | Token::Char(b':')) {
                return Err(self.fail("expression expected"));
            }
            self.comma()?;
            if self.current != Token::Char(b':') {
                return Err(self.fail("`:' expected for conditional expression"));
            }
            self.read_token()?;
            if self.current == Token::End {
                return Err(self.fail("expression expected"));
            }
            self.conditional()?;
        }
        Ok(())
    }

    /// Reads the binary operators of one level of precedence, lowest first, and the
    /// levels that bind tighter.
    fn binary(&mut self, level: usize) -> Read {
        const LEVELS: [&[Token]; 10] = [
            &[Token::Or],
            &[Token::And],
            &[Token::Char(b'|')],
            &[Token::Char(b'^')],
            &[Token::Char(b'&')],
            &[Token::EqEq, Token::NotEq],
            &[
                Token::LessEq,
                Token::GreaterEq,
                Token::Char(b'<'),
                Token::Char(b'>'),
            ],
            &[Token::ShiftLeft, Token::ShiftRight],
            &[Token::Char(b'+'), Token::Char(b'-')],
            &[Token::Char(b'*'), Token::Char(b'/'), Token::Char(b'%')],
        ];
        let Some(operators) = LEVELS.get(level) else {
            return self.power();
        };
        self.binary(level + 1)?;
        while operators.contains(&self.current) {
            self.read_token()?;
            self.binary(level + 1)?;
        }
        Ok(())
    }

    fn power(&mut self) -> Read {
        self.unary()?;
        while self.current == Token::Power {
            self.read_token()?;
            self.power()?;
            self.last = Token::Number;
        }
        Ok(())
    }

    fn unary(&mut self) -> Read {
        if matches!(self.current, Token::Char(b'!' | b'~' | b'-' | b'+')) {
            self.read_token()?;
            self.unary()?;
            self.last = Token::Number;
            Ok(())
        } else {
            self.operand()
        }
    }

    fn operand(&mut self) -> Read {
        match self.current {
            Token::PreInc | Token::PreDec => {
                self.last = self.current;
                self.read_token()?;
                if self.current != Token::Name {
                    return Err(
                        self.fail("identifier expected after pre-increment or pre-decrement")
                    );
                }
                // A number now, so that an assignment to it is an error.
                self.current = Token::Number;
                self.read_token()
            }
            Token::Char(b'(') => {
                self.read_token()?;
                self.comma()?;
                if self.current != Token::Char(b')') {
                    return Err(self.fail("missing `)'"));
                }
                self.read_token()
            }
            Token::Number => self.read_token(),
            Token::Name => {
                let saved = self.save();
                self.looking_ahead += 1;
                let ahead = self.read_token();
                self.looking_ahead -= 1;
                ahead?;
                if matches!(self.current, Token::PostInc | Token::PostDec) {
                    // A number now, so that an assignment to it is an error.
                    self.last = Token::Name;
                    self.current = Token::Number;
                } else {
                    self.restore(saved);
                }
                self.read_token()
            }
            _ => Err(self.fail(OPERAND_EXPECTED)),
        }
    }
}

/// Returns what is wrong with a number, if anything is: its base or one of its digits.
fn check_number(number: &[u8]) -> Option<&'static str> {
    let mut digits = number;
    let mut base: u64 = 10;
    let mut found_base = false;
    if let [b'0', rest @ ..] = digits {
        if rest.is_empty() {
            return None;
        }
        if let [b'x' | b'X', hex @ ..] = rest {
            base = 16;
            digits = hex;
        } else {
            base = 8;
            digits = rest;
        }
        found_base = true;
    }

    let mut value: u64 = 0;
    let mut index = 0;
    while let Some(&c) = digits.get(index) {
        index += 1;
        if c == b'#' {
            if found_base {
                return Some("invalid number");
            }
            if !(2..=64).contains(&value) {
                return Some("invalid arithmetic base");
            }
            base = value;
            value = 0;
            found_base = true;
            let next = digits.get(index).copied().unwrap_or(0);
            if !(next.is_ascii_alphanumeric() || matches!(next, b'_' | b'@')) {
                return Some("invalid integer constant");
            }
        } else {
            let digit = match c {
                b'0'..=b'9' => u64::from(c - b'0'),
                b'a'..=b'z' => u64::from(c - b'a') + 10,
                b'A'..=b'Z' => u64::from(c - b'A') + if base <= 36 { 10 } else { 36 },
                b'@' => 62,
                b'_' => 63,
                _ => break,
            };
            if digit >= base {
                return Some("value too great for base");
            }
            value = value.wrapping_mul(base).wrapping_add(digit);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::describe;

    fn told(expression: &str) -> Option<String> {
        describe(expression).map(|error| {
            format!(
                "{}: {} (error token is \"{}\")",
                error.expression, error.message, error.token
            )
        })
    }

    #[test]
    fn words_errors_as_bash_does() {
        let cases = [
            (
                "+",
                "+: arithmetic syntax error: operand expected (error token is \"+\")",
            ),
            (
                " 1 + ",
                "1 + : arithmetic syntax error: operand expected (error token is \"+ \")",
            ),
            (
                "1 2",
                "1 2: arithmetic syntax error in expression (error token is \"2\")",
            ),
            (
                "1.5",
                "1.5: arithmetic syntax error: invalid arithmetic operator (error token is \".5\")",
            ),
            (
                "1 + 08 + 2",
                "1 + 08: value too great for base (error token is \"08\")",
            ),
            (
                "1#0",
                "1#0: invalid arithmetic base (error token is \"1#0\")",
            ),
            ("2#", "2#: invalid integer constant (error token is \"2#\")"),
            (
                "1 ? : 3",
                "1 ? : 3: expression expected (error token is \": 3\")",
            ),
            (
                "1 ? 2",
                "1 ? 2: `:' expected for conditional expression (error token is \"2\")",
            ),
            (
                "1 = 2",
                "1 = 2: attempted assignment to non-variable (error token is \"= 2\")",
            ),
            (
                "a++ = 3",
                "a++ = 3: attempted assignment to non-variable (error token is \"= 3\")",
            ),
            (
                "1++",
                "1++: arithmetic syntax error: operand expected (error token is \"+\")",
            ),
            (
                "a+++",
                "a+++: arithmetic syntax error: operand expected (error token is \"+\")",
            ),
            (
                "a++b",
                "a++b: arithmetic syntax error in expression (error token is \"b\")",
            ),
            ("a[1", "a[1: bad array subscript (error token is \"a[1\")"),
            (
                "a.b",
                "a.b: arithmetic syntax error: invalid arithmetic operator (error token is \".b\")",
            ),
            (
                "x[1 2]",
                "1 2: arithmetic syntax error in expression (error token is \"2\")",
            ),
            (
                "(08)",
                "(08: value too great for base (error token is \"08\")",
            ),
            (
                "?!",
                "?!: arithmetic syntax error: operand expected (error token is \"?!\")",
            ),
            (
                "a = ",
                "a = : arithmetic syntax error: operand expected (error token is \"= \")",
            ),
        ];
        for (expression, want) in cases {
            assert_eq!(
                told(expression).as_deref(),
                Some(want),
                "expression: {expression}"
            );
        }
    }

    #[test]
    fn finds_nothing_wrong_with_what_bash_reads() {
        for expression in [
            "",
            " ",
            "1 + 2",
            "a = b ? c : d",
            "++i + j--",
            "10#08",
            "0x",
            "x[1] = 2",
            "-- i",
        ] {
            assert_eq!(told(expression), None, "expression: {expression}");
        }
    }
}
