//! SQL lexer: turns SQL text into tokens with line and column positions.
//!
//! Keywords are case-insensitive. Identifiers may be quoted with double
//! quotes, backticks, or square brackets. String literals use single
//! quotes with `''` for an embedded quote. `x'...'` is a blob literal.

use std::fmt;

/// The kind of a token. Keywords carry their upper-cased spelling so the
/// parser can match them without caring about the input's case.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TokenKind {
    Keyword(String),
    Ident,
    Integer,
    Real,
    Text,
    Blob,
    Placeholder,
    LParen,
    RParen,
    Comma,
    Semicolon,
    Dot,
    Star,
    Plus,
    Minus,
    Slash,
    Percent,
    PipePipe,
    Eq,
    NotEq,
    Lt,
    LtEq,
    Gt,
    GtEq,
    Eof,
}

/// One token, with the 1-based line and column where it starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Token {
    pub kind: TokenKind,
    /// The token's text. For keywords this is upper-cased, for string and
    /// blob literals it is the unescaped content, otherwise as written.
    pub text: String,
    pub line: usize,
    pub column: usize,
}

impl Token {
    /// True when this token is the given keyword, case-insensitively.
    pub fn is_keyword(&self, word: &str) -> bool {
        matches!(&self.kind, TokenKind::Keyword(k) if k == word)
    }

    /// True when this token is an identifier (quoted or not).
    pub fn is_ident(&self) -> bool {
        matches!(self.kind, TokenKind::Ident)
    }
}

/// A lexer error, with the 1-based line and column where it happened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LexError {
    pub message: String,
    pub line: usize,
    pub column: usize,
}

impl fmt::Display for LexError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} at line {}, column {}",
            self.message, self.line, self.column
        )
    }
}

impl std::error::Error for LexError {}

/// SQL keywords, upper-cased. Anything in this list lexes as a keyword
/// token instead of an identifier.
const KEYWORDS: &[&str] = &[
    "ALL",
    "AND",
    "AS",
    "ASC",
    "AUTOINCREMENT",
    "BEGIN",
    "BETWEEN",
    "BLOB",
    "BY",
    "CASE",
    "CHECK",
    "COMMIT",
    "CONSTRAINT",
    "CREATE",
    "CROSS",
    "DEFAULT",
    "DELETE",
    "DESC",
    "DISTINCT",
    "DROP",
    "ELSE",
    "END",
    "EXISTS",
    "FALSE",
    "FOREIGN",
    "FROM",
    "GROUP",
    "HAVING",
    "IF",
    "IN",
    "INDEX",
    "INNER",
    "INSERT",
    "INTEGER",
    "INTO",
    "IS",
    "JOIN",
    "KEY",
    "LEFT",
    "LIKE",
    "LIMIT",
    "NOT",
    "NULL",
    "OFFSET",
    "ON",
    "OR",
    "ORDER",
    "OUTER",
    "PRIMARY",
    "REAL",
    "REFERENCES",
    "ROLLBACK",
    "SELECT",
    "SET",
    "TABLE",
    "TEXT",
    "THEN",
    "TRANSACTION",
    "TRUE",
    "UNIQUE",
    "UPDATE",
    "VALUES",
    "WHEN",
    "WHERE",
];

/// Split SQL text into tokens. The returned list always ends with an
/// [`TokenKind::Eof`] token.
pub fn lex(input: &str) -> Result<Vec<Token>, LexError> {
    let chars: Vec<char> = input.chars().collect();
    let mut lexer = Lexer {
        chars: &chars,
        pos: 0,
        line: 1,
        column: 1,
    };
    let mut tokens = Vec::new();
    loop {
        let token = lexer.next_token()?;
        let done = token.kind == TokenKind::Eof;
        tokens.push(token);
        if done {
            break;
        }
    }
    Ok(tokens)
}

struct Lexer<'a> {
    chars: &'a [char],
    pos: usize,
    line: usize,
    column: usize,
}

impl<'a> Lexer<'a> {
    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn peek_at(&self, offset: usize) -> Option<char> {
        self.chars.get(self.pos + offset).copied()
    }

    fn advance(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.pos += 1;
        if ch == '\n' {
            self.line += 1;
            self.column = 1;
        } else {
            self.column += 1;
        }
        Some(ch)
    }

    fn error<T>(&self, message: &str) -> Result<T, LexError> {
        Err(LexError {
            message: message.to_string(),
            line: self.line,
            column: self.column,
        })
    }

    fn token(&self, kind: TokenKind, text: String, line: usize, column: usize) -> Token {
        Token {
            kind,
            text,
            line,
            column,
        }
    }

    fn next_token(&mut self) -> Result<Token, LexError> {
        self.skip_space_and_comments()?;
        let line = self.line;
        let column = self.column;
        let Some(ch) = self.peek() else {
            return Ok(self.token(TokenKind::Eof, String::new(), line, column));
        };
        match ch {
            '(' => {
                self.advance();
                Ok(self.token(TokenKind::LParen, "(".to_string(), line, column))
            }
            ')' => {
                self.advance();
                Ok(self.token(TokenKind::RParen, ")".to_string(), line, column))
            }
            ',' => {
                self.advance();
                Ok(self.token(TokenKind::Comma, ",".to_string(), line, column))
            }
            ';' => {
                self.advance();
                Ok(self.token(TokenKind::Semicolon, ";".to_string(), line, column))
            }
            '.' => {
                if self.peek_at(1).is_some_and(|c| c.is_ascii_digit()) {
                    self.lex_number(line, column)
                } else {
                    self.advance();
                    Ok(self.token(TokenKind::Dot, ".".to_string(), line, column))
                }
            }
            '*' => {
                self.advance();
                Ok(self.token(TokenKind::Star, "*".to_string(), line, column))
            }
            '+' => {
                self.advance();
                Ok(self.token(TokenKind::Plus, "+".to_string(), line, column))
            }
            '-' => {
                self.advance();
                Ok(self.token(TokenKind::Minus, "-".to_string(), line, column))
            }
            '/' => {
                self.advance();
                Ok(self.token(TokenKind::Slash, "/".to_string(), line, column))
            }
            '%' => {
                self.advance();
                Ok(self.token(TokenKind::Percent, "%".to_string(), line, column))
            }
            '?' => {
                self.advance();
                Ok(self.token(TokenKind::Placeholder, "?".to_string(), line, column))
            }
            '|' => {
                if self.peek_at(1) == Some('|') {
                    self.advance();
                    self.advance();
                    Ok(self.token(TokenKind::PipePipe, "||".to_string(), line, column))
                } else {
                    self.error("unexpected character '|'")
                }
            }
            '=' => {
                self.advance();
                Ok(self.token(TokenKind::Eq, "=".to_string(), line, column))
            }
            '<' => {
                self.advance();
                match self.peek() {
                    Some('=') => {
                        self.advance();
                        Ok(self.token(TokenKind::LtEq, "<=".to_string(), line, column))
                    }
                    Some('>') => {
                        self.advance();
                        Ok(self.token(TokenKind::NotEq, "<>".to_string(), line, column))
                    }
                    _ => Ok(self.token(TokenKind::Lt, "<".to_string(), line, column)),
                }
            }
            '>' => {
                self.advance();
                if self.peek() == Some('=') {
                    self.advance();
                    Ok(self.token(TokenKind::GtEq, ">=".to_string(), line, column))
                } else {
                    Ok(self.token(TokenKind::Gt, ">".to_string(), line, column))
                }
            }
            '!' => {
                self.advance();
                if self.peek() == Some('=') {
                    self.advance();
                    Ok(self.token(TokenKind::NotEq, "!=".to_string(), line, column))
                } else {
                    self.error("unexpected character '!'")
                }
            }
            '\'' => self.lex_string(line, column),
            '"' => self.lex_quoted_ident('"', line, column),
            '`' => self.lex_quoted_ident('`', line, column),
            '[' => self.lex_quoted_ident(']', line, column),
            c if c.is_ascii_digit() => self.lex_number(line, column),
            c if c.is_ascii_alphabetic() || c == '_' => self.lex_word(line, column),
            _ => self.error(&format!("unexpected character '{ch}'")),
        }
    }

    fn skip_space_and_comments(&mut self) -> Result<(), LexError> {
        loop {
            match self.peek() {
                Some(c) if c.is_whitespace() => {
                    self.advance();
                }
                Some('-') if self.peek_at(1) == Some('-') => {
                    while let Some(c) = self.peek() {
                        if c == '\n' {
                            break;
                        }
                        self.advance();
                    }
                }
                Some('/') if self.peek_at(1) == Some('*') => {
                    let line = self.line;
                    let column = self.column;
                    self.advance();
                    self.advance();
                    let mut closed = false;
                    while let Some(c) = self.peek() {
                        if c == '*' && self.peek_at(1) == Some('/') {
                            self.advance();
                            self.advance();
                            closed = true;
                            break;
                        }
                        self.advance();
                    }
                    if !closed {
                        return Err(LexError {
                            message: "unterminated block comment".to_string(),
                            line,
                            column,
                        });
                    }
                }
                _ => break,
            }
        }
        Ok(())
    }

    fn lex_word(&mut self, line: usize, column: usize) -> Result<Token, LexError> {
        let mut word = String::new();
        while let Some(c) = self.peek() {
            if c.is_ascii_alphanumeric() || c == '_' || c == '$' {
                word.push(c);
                self.advance();
            } else {
                break;
            }
        }
        // `x'...'` is a blob literal, not the identifier `x`.
        if (word == "x" || word == "X") && self.peek() == Some('\'') {
            return self.lex_blob(line, column);
        }
        let upper = word.to_ascii_uppercase();
        if KEYWORDS.contains(&upper.as_str()) {
            Ok(self.token(TokenKind::Keyword(upper), word, line, column))
        } else {
            Ok(self.token(TokenKind::Ident, word, line, column))
        }
    }

    fn lex_number(&mut self, line: usize, column: usize) -> Result<Token, LexError> {
        let mut text = String::new();
        let mut is_real = false;
        while let Some(c) = self.peek() {
            if c.is_ascii_digit() {
                text.push(c);
                self.advance();
            } else {
                break;
            }
        }
        if self.peek() == Some('.') && self.peek_at(1).is_some_and(|c| c.is_ascii_digit()) {
            is_real = true;
            text.push('.');
            self.advance();
            while let Some(c) = self.peek() {
                if c.is_ascii_digit() {
                    text.push(c);
                    self.advance();
                } else {
                    break;
                }
            }
        }
        if matches!(self.peek(), Some('e') | Some('E')) {
            is_real = true;
            text.push(self.advance().unwrap());
            if matches!(self.peek(), Some('+') | Some('-')) {
                text.push(self.advance().unwrap());
            }
            if !self.peek().is_some_and(|c| c.is_ascii_digit()) {
                return self.error("expected a digit in a number exponent");
            }
            while let Some(c) = self.peek() {
                if c.is_ascii_digit() {
                    text.push(c);
                    self.advance();
                } else {
                    break;
                }
            }
        }
        let kind = if is_real {
            TokenKind::Real
        } else {
            TokenKind::Integer
        };
        Ok(self.token(kind, text, line, column))
    }

    fn lex_string(&mut self, line: usize, column: usize) -> Result<Token, LexError> {
        self.advance(); // opening quote
        let mut text = String::new();
        loop {
            match self.peek() {
                None => {
                    return Err(LexError {
                        message: "unterminated string literal".to_string(),
                        line,
                        column,
                    });
                }
                Some('\'') => {
                    if self.peek_at(1) == Some('\'') {
                        text.push('\'');
                        self.advance();
                        self.advance();
                    } else {
                        self.advance();
                        break;
                    }
                }
                Some(c) => {
                    text.push(c);
                    self.advance();
                }
            }
        }
        Ok(self.token(TokenKind::Text, text, line, column))
    }

    fn lex_blob(&mut self, line: usize, column: usize) -> Result<Token, LexError> {
        self.advance(); // opening quote, the `x` was already consumed
        let mut text = String::new();
        loop {
            match self.peek() {
                None => {
                    return Err(LexError {
                        message: "unterminated blob literal".to_string(),
                        line,
                        column,
                    });
                }
                Some('\'') => {
                    self.advance();
                    break;
                }
                Some(c) => {
                    if !c.is_ascii_hexdigit() {
                        return self.error("blob literal must contain only hex digits");
                    }
                    text.push(c);
                    self.advance();
                }
            }
        }
        if !text.len().is_multiple_of(2) {
            return Err(LexError {
                message: "blob literal must have an even number of hex digits".to_string(),
                line,
                column,
            });
        }
        Ok(self.token(TokenKind::Blob, text, line, column))
    }

    fn lex_quoted_ident(
        &mut self,
        closer: char,
        line: usize,
        column: usize,
    ) -> Result<Token, LexError> {
        self.advance(); // opening quote or bracket
        let mut text = String::new();
        loop {
            match self.peek() {
                None => {
                    return Err(LexError {
                        message: "unterminated quoted identifier".to_string(),
                        line,
                        column,
                    });
                }
                Some(c) if c == closer => {
                    if closer != ']' && self.peek_at(1) == Some(closer) {
                        text.push(closer);
                        self.advance();
                        self.advance();
                    } else {
                        self.advance();
                        break;
                    }
                }
                Some(c) => {
                    text.push(c);
                    self.advance();
                }
            }
        }
        Ok(self.token(TokenKind::Ident, text, line, column))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(sql: &str) -> Vec<TokenKind> {
        lex(sql).unwrap().iter().map(|t| t.kind.clone()).collect()
    }

    #[test]
    fn keywords_are_case_insensitive() {
        let tokens = lex("select * from t where a = 1").unwrap();
        assert!(tokens[0].is_keyword("SELECT"));
        assert_eq!(tokens[0].text, "select");
        assert_eq!(tokens[1].kind, TokenKind::Star);
    }

    #[test]
    fn numbers_strings_and_blobs() {
        assert_eq!(
            kinds("42 3.14 1e3 'it''s' x'00ff'"),
            vec![
                TokenKind::Integer,
                TokenKind::Real,
                TokenKind::Real,
                TokenKind::Text,
                TokenKind::Blob,
                TokenKind::Eof,
            ]
        );
        let tokens = lex("42 3.14 'it''s' x'00ff'").unwrap();
        assert_eq!(tokens[2].text, "it's");
        assert_eq!(tokens[3].text, "00ff");
    }

    #[test]
    fn quoted_identifiers() {
        let tokens = lex(r#"select "my col", `other`, [third] from t"#).unwrap();
        assert_eq!(tokens[1].text, "my col");
        assert_eq!(tokens[3].text, "other");
        assert_eq!(tokens[5].text, "third");
        assert!(
            tokens
                .iter()
                .all(|t| t.kind != TokenKind::Keyword("SELECT".to_string()) || t.text == "select")
        );
    }

    #[test]
    fn comments_are_skipped() {
        let tokens = lex("select -- a comment\n1 /* block */ + 2").unwrap();
        assert_eq!(tokens[1].kind, TokenKind::Integer);
        assert_eq!(tokens[2].kind, TokenKind::Plus);
        assert_eq!(tokens[3].kind, TokenKind::Integer);
    }

    #[test]
    fn positions_track_lines_and_columns() {
        let tokens = lex("select\n  42").unwrap();
        assert_eq!((tokens[1].line, tokens[1].column), (2, 3));
    }

    #[test]
    fn unterminated_string_is_an_error_with_position() {
        let err = lex("select 'oops").unwrap_err();
        assert_eq!((err.line, err.column), (1, 8));
        assert!(err.message.contains("unterminated"));
    }

    #[test]
    fn operators_lex() {
        assert_eq!(
            kinds("a <> b != c <= d >= e || f"),
            vec![
                TokenKind::Ident,
                TokenKind::NotEq,
                TokenKind::Ident,
                TokenKind::NotEq,
                TokenKind::Ident,
                TokenKind::LtEq,
                TokenKind::Ident,
                TokenKind::GtEq,
                TokenKind::Ident,
                TokenKind::PipePipe,
                TokenKind::Ident,
                TokenKind::Eof,
            ]
        );
    }
}
