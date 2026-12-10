//! SQL parser: turns tokens from the lexer into the syntax tree in `ast`.
//!
//! A recursive-descent parser. Expressions use precedence climbing:
//! `OR` binds loosest, then `AND`, then `NOT`, then comparisons, then
//! `+`/`-`/`||`, then `*`/`/`/`%`, then unary `-`/`+`, then primaries.

use std::fmt;

use crate::ast::{
    BinaryOp, ColumnDef, CreateIndex, CreateTable, DataType, Expr, Literal, Statement, UnaryOp,
};
use crate::lexer::{LexError, Token, TokenKind, lex};

/// Parse one SQL statement from text, e.g. `SELECT * FROM users`.
pub fn parse_statement(input: &str) -> Result<Statement, ParseError> {
    let tokens = lex(input)?;
    let mut parser = Parser::new(tokens);
    let statement = parser.parse_one_statement()?;
    parser.expect_eof()?;
    Ok(statement)
}

/// Parse SQL text into statements, separated by `;`. An empty input parses
/// to no statements, and a trailing `;` is allowed.
pub fn parse_sql(input: &str) -> Result<Vec<Statement>, ParseError> {
    let tokens = lex(input)?;
    let mut parser = Parser::new(tokens);
    let mut statements = Vec::new();
    while !parser.at_eof() {
        if parser.eat_kind(&TokenKind::Semicolon) {
            continue;
        }
        statements.push(parser.parse_one_statement()?);
        if !parser.at_eof() {
            parser.expect_kind(&TokenKind::Semicolon)?;
        }
    }
    Ok(statements)
}

/// A parse error, with the 1-based line and column where it happened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError {
    pub message: String,
    pub line: usize,
    pub column: usize,
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} at line {}, column {}",
            self.message, self.line, self.column
        )
    }
}

impl std::error::Error for ParseError {}

impl From<LexError> for ParseError {
    fn from(err: LexError) -> ParseError {
        ParseError {
            message: err.message,
            line: err.line,
            column: err.column,
        }
    }
}

/// Parse one expression from SQL text, e.g. `a + 1` or `name LIKE 'x%'`.
pub fn parse_expression(input: &str) -> Result<Expr, ParseError> {
    let tokens = lex(input)?;
    let mut parser = Parser::new(tokens);
    let expr = parser.parse_expr()?;
    parser.expect_eof()?;
    Ok(expr)
}

/// A token stream with a cursor. Statement parsers build on this.
pub struct Parser {
    tokens: Vec<Token>,
    pos: usize,
}

impl Parser {
    /// A parser over tokens, which must end with an `Eof` token (as
    /// produced by [`lex`]).
    pub fn new(tokens: Vec<Token>) -> Parser {
        Parser { tokens, pos: 0 }
    }

    fn peek(&self) -> &Token {
        self.tokens
            .get(self.pos)
            .unwrap_or_else(|| self.tokens.last().unwrap())
    }

    fn peek_kind(&self) -> &TokenKind {
        &self.peek().kind
    }

    fn next(&mut self) -> Token {
        let token = self.peek().clone();
        if self.pos + 1 < self.tokens.len() {
            self.pos += 1;
        }
        token
    }

    fn at_eof(&self) -> bool {
        self.peek_kind() == &TokenKind::Eof
    }

    fn at_keyword(&self, word: &str) -> bool {
        self.peek().is_keyword(word)
    }

    fn eat_keyword(&mut self, word: &str) -> bool {
        if self.at_keyword(word) {
            self.next();
            true
        } else {
            false
        }
    }

    fn expect_keyword(&mut self, word: &str) -> Result<Token, ParseError> {
        if self.at_keyword(word) {
            Ok(self.next())
        } else {
            self.error(&format!("expected {word}, found {}", self.describe_peek()))
        }
    }

    fn expect_kind(&mut self, kind: &TokenKind) -> Result<Token, ParseError> {
        if self.peek_kind() == kind {
            Ok(self.next())
        } else {
            self.error(&format!(
                "expected {kind:?}, found {}",
                self.describe_peek()
            ))
        }
    }

    fn expect_eof(&mut self) -> Result<(), ParseError> {
        if self.at_eof() {
            Ok(())
        } else {
            self.error(&format!("unexpected {}", self.describe_peek()))
        }
    }

    /// The next identifier's text, or an error naming what was found.
    /// Quoted identifiers are identifiers too; keywords are not.
    pub fn expect_ident(&mut self) -> Result<String, ParseError> {
        if self.peek().is_ident() {
            Ok(self.next().text)
        } else {
            self.error(&format!(
                "expected an identifier, found {}",
                self.describe_peek()
            ))
        }
    }

    fn describe_peek(&self) -> String {
        let token = self.peek();
        if token.kind == TokenKind::Eof {
            "end of input".to_string()
        } else if token.text.is_empty() {
            format!("{:?}", token.kind)
        } else {
            format!("'{}'", token.text)
        }
    }

    fn error<T>(&self, message: &str) -> Result<T, ParseError> {
        let token = self.peek();
        Err(ParseError {
            message: message.to_string(),
            line: token.line,
            column: token.column,
        })
    }

    /// Parse an expression, the entry point for expression parsing.
    pub fn parse_expr(&mut self) -> Result<Expr, ParseError> {
        self.parse_or()
    }

    fn parse_or(&mut self) -> Result<Expr, ParseError> {
        let mut left = self.parse_and()?;
        while self.eat_keyword("OR") {
            let right = self.parse_and()?;
            left = Expr::Binary {
                op: BinaryOp::Or,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_and(&mut self) -> Result<Expr, ParseError> {
        let mut left = self.parse_not()?;
        while self.eat_keyword("AND") {
            let right = self.parse_not()?;
            left = Expr::Binary {
                op: BinaryOp::And,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_not(&mut self) -> Result<Expr, ParseError> {
        if self.eat_keyword("NOT") {
            let expr = self.parse_not()?;
            Ok(Expr::Unary {
                op: UnaryOp::Not,
                expr: Box::new(expr),
            })
        } else {
            self.parse_comparison()
        }
    }

    fn parse_comparison(&mut self) -> Result<Expr, ParseError> {
        let mut left = self.parse_additive()?;
        loop {
            let op = match self.peek_kind() {
                TokenKind::Eq => Some(BinaryOp::Eq),
                TokenKind::NotEq => Some(BinaryOp::NotEq),
                TokenKind::Lt => Some(BinaryOp::Lt),
                TokenKind::LtEq => Some(BinaryOp::LtEq),
                TokenKind::Gt => Some(BinaryOp::Gt),
                TokenKind::GtEq => Some(BinaryOp::GtEq),
                _ => None,
            };
            if let Some(op) = op {
                self.next();
                let right = self.parse_additive()?;
                left = Expr::Binary {
                    op,
                    left: Box::new(left),
                    right: Box::new(right),
                };
                continue;
            }
            if self.at_keyword("IS") {
                self.next();
                let negated = self.eat_keyword("NOT");
                self.expect_keyword("NULL")?;
                left = Expr::IsNull {
                    expr: Box::new(left),
                    negated,
                };
                continue;
            }
            let negated = self.eat_keyword("NOT");
            if self.at_keyword("IN") {
                self.next();
                self.expect_kind(&TokenKind::LParen)?;
                let mut values = Vec::new();
                if self.peek_kind() != &TokenKind::RParen {
                    loop {
                        values.push(self.parse_expr()?);
                        if !self.eat_kind(&TokenKind::Comma) {
                            break;
                        }
                    }
                }
                self.expect_kind(&TokenKind::RParen)?;
                left = Expr::InList {
                    expr: Box::new(left),
                    values,
                    negated,
                };
                continue;
            }
            if self.at_keyword("LIKE") {
                self.next();
                let pattern = self.parse_additive()?;
                left = Expr::Like {
                    expr: Box::new(left),
                    pattern: Box::new(pattern),
                    negated,
                };
                continue;
            }
            if self.at_keyword("BETWEEN") {
                self.next();
                let low = self.parse_additive()?;
                self.expect_keyword("AND")?;
                let high = self.parse_additive()?;
                left = Expr::Between {
                    expr: Box::new(left),
                    low: Box::new(low),
                    high: Box::new(high),
                    negated,
                };
                continue;
            }
            if negated {
                return self.error("expected IN, LIKE or BETWEEN after NOT");
            }
            break;
        }
        Ok(left)
    }

    fn eat_kind(&mut self, kind: &TokenKind) -> bool {
        if self.peek_kind() == kind {
            self.next();
            true
        } else {
            false
        }
    }

    fn parse_additive(&mut self) -> Result<Expr, ParseError> {
        let mut left = self.parse_multiplicative()?;
        loop {
            let op = match self.peek_kind() {
                TokenKind::Plus => BinaryOp::Add,
                TokenKind::Minus => BinaryOp::Sub,
                TokenKind::PipePipe => BinaryOp::Concat,
                _ => break,
            };
            self.next();
            let right = self.parse_multiplicative()?;
            left = Expr::Binary {
                op,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_multiplicative(&mut self) -> Result<Expr, ParseError> {
        let mut left = self.parse_unary()?;
        loop {
            let op = match self.peek_kind() {
                TokenKind::Star => BinaryOp::Mul,
                TokenKind::Slash => BinaryOp::Div,
                TokenKind::Percent => BinaryOp::Mod,
                _ => break,
            };
            self.next();
            let right = self.parse_unary()?;
            left = Expr::Binary {
                op,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_unary(&mut self) -> Result<Expr, ParseError> {
        match self.peek_kind() {
            TokenKind::Minus => {
                self.next();
                let expr = self.parse_unary()?;
                Ok(Expr::Unary {
                    op: UnaryOp::Neg,
                    expr: Box::new(expr),
                })
            }
            TokenKind::Plus => {
                self.next();
                let expr = self.parse_unary()?;
                Ok(Expr::Unary {
                    op: UnaryOp::Pos,
                    expr: Box::new(expr),
                })
            }
            _ => self.parse_primary(),
        }
    }

    fn parse_primary(&mut self) -> Result<Expr, ParseError> {
        let token = self.peek().clone();
        match &token.kind {
            TokenKind::Integer => {
                self.next();
                match token.text.parse::<i64>() {
                    Ok(value) => Ok(Expr::Literal(Literal::Integer(value))),
                    Err(_) => self.error("integer literal is out of range"),
                }
            }
            TokenKind::Real => {
                self.next();
                match token.text.parse::<f64>() {
                    Ok(value) => Ok(Expr::Literal(Literal::Real(value))),
                    Err(_) => self.error("number literal is not a valid real number"),
                }
            }
            TokenKind::Text => {
                self.next();
                Ok(Expr::Literal(Literal::Text(token.text)))
            }
            TokenKind::Blob => {
                self.next();
                Ok(Expr::Literal(Literal::Blob(hex_to_bytes(&token.text)?)))
            }
            TokenKind::Placeholder => {
                self.next();
                Ok(Expr::Placeholder)
            }
            TokenKind::LParen => {
                self.next();
                let expr = self.parse_expr()?;
                self.expect_kind(&TokenKind::RParen)?;
                Ok(expr)
            }
            TokenKind::Ident => {
                self.next();
                let name = token.text;
                if self.peek_kind() == &TokenKind::LParen {
                    self.parse_function_call(name)
                } else if self.peek_kind() == &TokenKind::Dot {
                    self.next();
                    let column = self.expect_ident()?;
                    Ok(Expr::Column {
                        table: Some(name),
                        name: column,
                    })
                } else {
                    Ok(Expr::Column { table: None, name })
                }
            }
            TokenKind::Keyword(word) => match word.as_str() {
                "TRUE" => {
                    self.next();
                    Ok(Expr::Literal(Literal::Boolean(true)))
                }
                "FALSE" => {
                    self.next();
                    Ok(Expr::Literal(Literal::Boolean(false)))
                }
                "NULL" => {
                    self.next();
                    Ok(Expr::Literal(Literal::Null))
                }
                _ => self.error(&format!("expected an expression, found '{}'", token.text)),
            },
            _ => self.error(&format!(
                "expected an expression, found {}",
                self.describe_peek()
            )),
        }
    }

    fn parse_function_call(&mut self, name: String) -> Result<Expr, ParseError> {
        self.expect_kind(&TokenKind::LParen)?;
        let distinct = self.eat_keyword("DISTINCT");
        let mut args = Vec::new();
        let mut star = false;
        if self.eat_kind(&TokenKind::Star) {
            star = true;
        } else if self.peek_kind() != &TokenKind::RParen {
            loop {
                args.push(self.parse_expr()?);
                if !self.eat_kind(&TokenKind::Comma) {
                    break;
                }
            }
        }
        self.expect_kind(&TokenKind::RParen)?;
        Ok(Expr::Function {
            name,
            args,
            distinct,
            star,
        })
    }

    /// Parse one statement starting at the current token.
    pub fn parse_one_statement(&mut self) -> Result<Statement, ParseError> {
        if self.at_keyword("CREATE") {
            self.parse_create()
        } else if self.at_keyword("INSERT") {
            self.parse_insert()
        } else if self.at_keyword("SELECT") {
            Ok(Statement::Select(Box::new(self.parse_select()?)))
        } else if self.at_keyword("UPDATE") {
            self.parse_update()
        } else if self.at_keyword("DELETE") {
            self.parse_delete()
        } else if self.at_keyword("DROP") {
            self.parse_drop()
        } else {
            self.error(&format!(
                "expected a statement, found {}",
                self.describe_peek()
            ))
        }
    }

    fn parse_create(&mut self) -> Result<Statement, ParseError> {
        self.expect_keyword("CREATE")?;
        let unique = self.eat_keyword("UNIQUE");
        if self.at_keyword("TABLE") {
            if unique {
                return self.error("UNIQUE is not valid before TABLE");
            }
            Ok(Statement::CreateTable(self.parse_create_table()?))
        } else if self.at_keyword("INDEX") {
            Ok(Statement::CreateIndex(self.parse_create_index(unique)?))
        } else {
            self.error(&format!(
                "expected TABLE or INDEX after CREATE, found {}",
                self.describe_peek()
            ))
        }
    }

    fn parse_if_not_exists(&mut self) -> Result<bool, ParseError> {
        if self.eat_keyword("IF") {
            self.expect_keyword("NOT")?;
            self.expect_keyword("EXISTS")?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn parse_create_table(&mut self) -> Result<CreateTable, ParseError> {
        self.expect_keyword("TABLE")?;
        let if_not_exists = self.parse_if_not_exists()?;
        let name = self.expect_ident()?;
        self.expect_kind(&TokenKind::LParen)?;
        let mut columns = Vec::new();
        let mut primary_key = Vec::new();
        let mut unique_keys = Vec::new();
        loop {
            if self.at_keyword("PRIMARY") {
                self.next();
                self.expect_keyword("KEY")?;
                primary_key = self.parse_ident_list()?;
            } else if self.at_keyword("UNIQUE") {
                self.next();
                unique_keys.push(self.parse_ident_list()?);
            } else if self.at_keyword("CONSTRAINT") {
                self.next();
                let _constraint_name = self.expect_ident()?;
                if self.at_keyword("PRIMARY") {
                    self.next();
                    self.expect_keyword("KEY")?;
                    primary_key = self.parse_ident_list()?;
                } else if self.at_keyword("UNIQUE") {
                    self.next();
                    unique_keys.push(self.parse_ident_list()?);
                } else {
                    return self.error("only PRIMARY KEY and UNIQUE constraints are supported");
                }
            } else if self.at_keyword("FOREIGN") || self.at_keyword("CHECK") {
                return self.error("FOREIGN KEY and CHECK constraints are not supported yet");
            } else {
                columns.push(self.parse_column_def()?);
            }
            if !self.eat_kind(&TokenKind::Comma) {
                break;
            }
        }
        self.expect_kind(&TokenKind::RParen)?;
        Ok(CreateTable {
            name,
            if_not_exists,
            columns,
            primary_key,
            unique_keys,
        })
    }

    fn parse_ident_list(&mut self) -> Result<Vec<String>, ParseError> {
        self.expect_kind(&TokenKind::LParen)?;
        let mut names = Vec::new();
        loop {
            names.push(self.expect_ident()?);
            if !self.eat_kind(&TokenKind::Comma) {
                break;
            }
        }
        self.expect_kind(&TokenKind::RParen)?;
        Ok(names)
    }

    fn parse_column_def(&mut self) -> Result<ColumnDef, ParseError> {
        let name = self.expect_ident()?;
        let data_type = self.parse_data_type()?;
        let mut column = ColumnDef::new(&name, data_type);
        loop {
            if self.at_keyword("PRIMARY") {
                self.next();
                self.expect_keyword("KEY")?;
                column.primary_key = true;
            } else if self.at_keyword("NOT") {
                self.next();
                self.expect_keyword("NULL")?;
                column.not_null = true;
            } else if self.eat_keyword("NULL") {
                // Explicitly nullable: the default, nothing to record.
            } else if self.eat_keyword("UNIQUE") {
                column.unique = true;
            } else if self.eat_keyword("DEFAULT") {
                column.default = Some(self.parse_expr()?);
            } else if self.eat_keyword("AUTOINCREMENT") {
                // Accepted for compatibility; Bedrock has no rowid yet.
            } else if self.at_keyword("CHECK") || self.at_keyword("REFERENCES") {
                return self.error("CHECK and REFERENCES constraints are not supported yet");
            } else {
                break;
            }
        }
        Ok(column)
    }

    fn parse_data_type(&mut self) -> Result<DataType, ParseError> {
        if self.eat_keyword("INTEGER") {
            Ok(DataType::Integer)
        } else if self.eat_keyword("REAL") {
            Ok(DataType::Real)
        } else if self.eat_keyword("TEXT") {
            Ok(DataType::Text)
        } else if self.eat_keyword("BLOB") {
            Ok(DataType::Blob)
        } else {
            self.error(&format!(
                "expected a column type (INTEGER, REAL, TEXT or BLOB), found {}",
                self.describe_peek()
            ))
        }
    }

    fn parse_create_index(&mut self, unique: bool) -> Result<CreateIndex, ParseError> {
        self.expect_keyword("INDEX")?;
        let if_not_exists = self.parse_if_not_exists()?;
        let name = self.expect_ident()?;
        self.expect_keyword("ON")?;
        let table = self.expect_ident()?;
        self.expect_kind(&TokenKind::LParen)?;
        let mut columns = Vec::new();
        loop {
            columns.push(self.expect_ident()?);
            // A sort direction is allowed but not stored yet.
            let _ = self.eat_keyword("ASC");
            let _ = self.eat_keyword("DESC");
            if !self.eat_kind(&TokenKind::Comma) {
                break;
            }
        }
        self.expect_kind(&TokenKind::RParen)?;
        Ok(CreateIndex {
            unique,
            name,
            if_not_exists,
            table,
            columns,
        })
    }

    fn parse_insert(&mut self) -> Result<Statement, ParseError> {
        self.error("INSERT is not parsed yet")
    }

    fn parse_select(&mut self) -> Result<crate::ast::Select, ParseError> {
        self.error("SELECT is not parsed yet")
    }

    fn parse_update(&mut self) -> Result<Statement, ParseError> {
        self.error("UPDATE is not parsed yet")
    }

    fn parse_delete(&mut self) -> Result<Statement, ParseError> {
        self.error("DELETE is not parsed yet")
    }

    fn parse_drop(&mut self) -> Result<Statement, ParseError> {
        self.error("DROP is not parsed yet")
    }
}

/// Decode an even-length hex string into bytes. The lexer already checked
/// that the text is hex digits of even length.
fn hex_to_bytes(text: &str) -> Result<Vec<u8>, ParseError> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    let mut i = 0;
    while i < bytes.len() {
        let high = hex_value(bytes[i]);
        let low = hex_value(bytes[i + 1]);
        match (high, low) {
            (Some(h), Some(l)) => out.push(h * 16 + l),
            _ => {
                return Err(ParseError {
                    message: "blob literal must contain only hex digits".to_string(),
                    line: 1,
                    column: 1,
                });
            }
        }
        i += 2;
    }
    Ok(out)
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ast::BinaryOp;

    #[test]
    fn precedence_and_or() {
        // `AND` binds tighter than `OR`.
        let expr = parse_expression("a OR b AND c").unwrap();
        assert!(matches!(
            expr,
            Expr::Binary {
                op: BinaryOp::Or,
                ..
            }
        ));
        if let Expr::Binary { right, .. } = expr {
            assert!(matches!(
                *right,
                Expr::Binary {
                    op: BinaryOp::And,
                    ..
                }
            ));
        }
    }

    #[test]
    fn not_applies_to_a_comparison() {
        let expr = parse_expression("NOT a = b").unwrap();
        assert!(matches!(
            expr,
            Expr::Unary {
                op: UnaryOp::Not,
                ..
            }
        ));
    }

    #[test]
    fn comparison_chain_and_special_forms() {
        assert!(matches!(
            parse_expression("age >= 18").unwrap(),
            Expr::Binary {
                op: BinaryOp::GtEq,
                ..
            }
        ));
        assert!(matches!(
            parse_expression("name IS NOT NULL").unwrap(),
            Expr::IsNull { negated: true, .. }
        ));
        assert!(matches!(
            parse_expression("x NOT IN (1, 2)").unwrap(),
            Expr::InList { negated: true, .. }
        ));
        assert!(matches!(
            parse_expression("n BETWEEN 1 AND 5").unwrap(),
            Expr::Between { negated: false, .. }
        ));
        assert!(matches!(
            parse_expression("name LIKE 'a%'").unwrap(),
            Expr::Like { .. }
        ));
    }

    #[test]
    fn functions_and_placeholders() {
        let expr = parse_expression("count(*) + sum(distinct score)").unwrap();
        assert!(matches!(
            expr,
            Expr::Binary {
                op: BinaryOp::Add,
                ..
            }
        ));
        assert_eq!(parse_expression("?").unwrap(), Expr::Placeholder);
        assert_eq!(
            parse_expression("u.id").unwrap(),
            Expr::Column {
                table: Some("u".to_string()),
                name: "id".to_string()
            }
        );
    }

    #[test]
    fn bad_expression_reports_position() {
        let err = parse_expression("a +\n* b").unwrap_err();
        assert_eq!((err.line, err.column), (2, 1));
    }

    #[test]
    fn trailing_tokens_are_an_error() {
        assert!(parse_expression("1 2").is_err());
    }

    #[test]
    fn create_table_parses_columns_and_constraints() {
        let statement = parse_statement(
            "CREATE TABLE IF NOT EXISTS users (id INTEGER PRIMARY KEY, \
             name TEXT NOT NULL, score REAL DEFAULT 0.0, data BLOB UNIQUE, \
             PRIMARY KEY (id), UNIQUE (name))",
        )
        .unwrap();
        let Statement::CreateTable(table) = statement else {
            panic!("expected a CREATE TABLE statement");
        };
        assert_eq!(table.name, "users");
        assert!(table.if_not_exists);
        assert_eq!(table.columns.len(), 4);
        assert!(table.columns[0].primary_key);
        assert!(table.columns[1].not_null);
        assert_eq!(
            table.columns[2].default,
            Some(Expr::Literal(Literal::Real(0.0)))
        );
        assert!(table.columns[3].unique);
        assert_eq!(table.primary_key, vec!["id"]);
        assert_eq!(table.unique_keys, vec![vec!["name".to_string()]]);
    }

    #[test]
    fn create_index_parses() {
        let statement = parse_statement("CREATE UNIQUE INDEX idx_name ON users (name)").unwrap();
        let Statement::CreateIndex(index) = statement else {
            panic!("expected a CREATE INDEX statement");
        };
        assert!(index.unique);
        assert_eq!(index.table, "users");
        assert_eq!(index.columns, vec!["name"]);
    }

    #[test]
    fn parse_sql_splits_statements() {
        let statements =
            parse_sql("CREATE TABLE t (id INTEGER); CREATE INDEX i ON t (id);").unwrap();
        assert_eq!(statements.len(), 2);
        assert!(parse_sql("").unwrap().is_empty());
    }

    #[test]
    fn bad_column_type_reports_position() {
        let err = parse_statement("CREATE TABLE t (id VARCHAR)").unwrap_err();
        assert_eq!((err.line, err.column), (1, 20));
    }
}
