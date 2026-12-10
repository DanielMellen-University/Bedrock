//! SQL parser: turns tokens from the lexer into the syntax tree in `ast`.
//!
//! A recursive-descent parser. Expressions use precedence climbing:
//! `OR` binds loosest, then `AND`, then `NOT`, then comparisons, then
//! `+`/`-`/`||`, then `*`/`/`/`%`, then unary `-`/`+`, then primaries.

use std::fmt;

use crate::ast::{
    BinaryOp, ColumnDef, CreateIndex, CreateTable, DataType, Delete, Expr, Insert, Join, JoinKind,
    Literal, OrderBy, Select, SelectItem, Statement, TableRef, UnaryOp, Update,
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

    /// The token `offset` places ahead, or the last token (the `Eof`) when
    /// past the end. Used for two-token lookahead in the `SELECT` list.
    fn peek_at(&self, offset: usize) -> &Token {
        self.tokens
            .get(self.pos + offset)
            .unwrap_or_else(|| self.tokens.last().unwrap())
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
        self.expect_keyword("INSERT")?;
        self.expect_keyword("INTO")?;
        let table = self.expect_ident()?;
        let columns = if self.eat_kind(&TokenKind::LParen) {
            let mut columns = Vec::new();
            loop {
                columns.push(self.expect_ident()?);
                if !self.eat_kind(&TokenKind::Comma) {
                    break;
                }
            }
            self.expect_kind(&TokenKind::RParen)?;
            columns
        } else {
            Vec::new()
        };
        if self.at_keyword("SELECT") {
            let select = self.parse_select()?;
            return Ok(Statement::Insert(Insert {
                table,
                columns,
                rows: Vec::new(),
                select: Some(Box::new(select)),
            }));
        }
        if self.eat_keyword("DEFAULT") {
            self.expect_keyword("VALUES")?;
            return Ok(Statement::Insert(Insert {
                table,
                columns,
                rows: Vec::new(),
                select: None,
            }));
        }
        self.expect_keyword("VALUES")?;
        let mut rows = Vec::new();
        loop {
            self.expect_kind(&TokenKind::LParen)?;
            let mut row = Vec::new();
            loop {
                row.push(self.parse_expr()?);
                if !self.eat_kind(&TokenKind::Comma) {
                    break;
                }
            }
            self.expect_kind(&TokenKind::RParen)?;
            rows.push(row);
            if !self.eat_kind(&TokenKind::Comma) {
                break;
            }
        }
        Ok(Statement::Insert(Insert {
            table,
            columns,
            rows,
            select: None,
        }))
    }

    fn parse_select(&mut self) -> Result<Select, ParseError> {
        self.expect_keyword("SELECT")?;
        let distinct = self.eat_keyword("DISTINCT");
        let mut items = Vec::new();
        loop {
            items.push(self.parse_select_item()?);
            if !self.eat_kind(&TokenKind::Comma) {
                break;
            }
        }
        let from = if self.eat_keyword("FROM") {
            Some(self.parse_table_ref()?)
        } else {
            None
        };
        let mut joins = Vec::new();
        while self.at_keyword("JOIN")
            || self.at_keyword("INNER")
            || self.at_keyword("LEFT")
            || self.at_keyword("CROSS")
        {
            joins.push(self.parse_join()?);
        }
        let where_clause = if self.eat_keyword("WHERE") {
            Some(self.parse_expr()?)
        } else {
            None
        };
        let group_by = if self.eat_keyword("GROUP") {
            self.expect_keyword("BY")?;
            let mut exprs = Vec::new();
            loop {
                exprs.push(self.parse_expr()?);
                if !self.eat_kind(&TokenKind::Comma) {
                    break;
                }
            }
            exprs
        } else {
            Vec::new()
        };
        let having = if self.eat_keyword("HAVING") {
            Some(self.parse_expr()?)
        } else {
            None
        };
        let mut order_by = Vec::new();
        if self.eat_keyword("ORDER") {
            self.expect_keyword("BY")?;
            loop {
                let expr = self.parse_expr()?;
                let descending = if self.eat_keyword("DESC") {
                    true
                } else {
                    let _ = self.eat_keyword("ASC");
                    false
                };
                order_by.push(OrderBy { expr, descending });
                if !self.eat_kind(&TokenKind::Comma) {
                    break;
                }
            }
        }
        let limit = if self.eat_keyword("LIMIT") {
            Some(self.parse_expr()?)
        } else {
            None
        };
        let offset = if self.eat_keyword("OFFSET") {
            Some(self.parse_expr()?)
        } else {
            None
        };
        Ok(Select {
            distinct,
            items,
            from,
            joins,
            where_clause,
            group_by,
            having,
            order_by,
            limit,
            offset,
        })
    }

    /// One item in a `SELECT` list: `*`, `table.*`, or an expression with
    /// an optional alias (`AS name` or a bare identifier).
    fn parse_select_item(&mut self) -> Result<SelectItem, ParseError> {
        if self.eat_kind(&TokenKind::Star) {
            return Ok(SelectItem::Star);
        }
        if self.peek().is_ident()
            && self.peek_at(1).kind == TokenKind::Dot
            && self.peek_at(2).kind == TokenKind::Star
        {
            let table = self.next().text;
            self.next();
            self.next();
            return Ok(SelectItem::TableStar(table));
        }
        let expr = self.parse_expr()?;
        let alias = if self.eat_keyword("AS") {
            Some(self.expect_ident()?)
        } else if self.peek().is_ident() {
            Some(self.next().text)
        } else {
            None
        };
        Ok(SelectItem::Expr { expr, alias })
    }

    /// A table in a `FROM` or `JOIN` clause, with an optional alias.
    fn parse_table_ref(&mut self) -> Result<TableRef, ParseError> {
        let name = self.expect_ident()?;
        let alias = if self.eat_keyword("AS") {
            Some(self.expect_ident()?)
        } else if self.peek().is_ident() {
            Some(self.next().text)
        } else {
            None
        };
        Ok(TableRef { name, alias })
    }

    /// One `JOIN ... ON ...` clause. `CROSS JOIN` has no condition.
    fn parse_join(&mut self) -> Result<Join, ParseError> {
        let kind = if self.eat_keyword("CROSS") {
            self.expect_keyword("JOIN")?;
            JoinKind::Cross
        } else if self.eat_keyword("LEFT") {
            let _ = self.eat_keyword("OUTER");
            self.expect_keyword("JOIN")?;
            JoinKind::Left
        } else {
            let _ = self.eat_keyword("INNER");
            self.expect_keyword("JOIN")?;
            JoinKind::Inner
        };
        let table = self.parse_table_ref()?;
        let on = if kind == JoinKind::Cross {
            None
        } else {
            self.expect_keyword("ON")?;
            Some(self.parse_expr()?)
        };
        Ok(Join { kind, table, on })
    }

    fn parse_update(&mut self) -> Result<Statement, ParseError> {
        self.expect_keyword("UPDATE")?;
        let table = self.expect_ident()?;
        self.expect_keyword("SET")?;
        let mut assignments = Vec::new();
        loop {
            let column = self.expect_ident()?;
            self.expect_kind(&TokenKind::Eq)?;
            let value = self.parse_expr()?;
            assignments.push((column, value));
            if !self.eat_kind(&TokenKind::Comma) {
                break;
            }
        }
        let where_clause = if self.eat_keyword("WHERE") {
            Some(self.parse_expr()?)
        } else {
            None
        };
        Ok(Statement::Update(Update {
            table,
            assignments,
            where_clause,
        }))
    }

    fn parse_delete(&mut self) -> Result<Statement, ParseError> {
        self.expect_keyword("DELETE")?;
        self.expect_keyword("FROM")?;
        let table = self.expect_ident()?;
        let where_clause = if self.eat_keyword("WHERE") {
            Some(self.parse_expr()?)
        } else {
            None
        };
        Ok(Statement::Delete(Delete {
            table,
            where_clause,
        }))
    }

    fn parse_drop(&mut self) -> Result<Statement, ParseError> {
        self.expect_keyword("DROP")?;
        if self.eat_keyword("TABLE") {
            let if_exists = self.parse_if_exists()?;
            let name = self.expect_ident()?;
            Ok(Statement::DropTable { name, if_exists })
        } else if self.eat_keyword("INDEX") {
            let if_exists = self.parse_if_exists()?;
            let name = self.expect_ident()?;
            Ok(Statement::DropIndex { name, if_exists })
        } else {
            self.error(&format!(
                "expected TABLE or INDEX after DROP, found {}",
                self.describe_peek()
            ))
        }
    }

    /// An optional `IF EXISTS` after `DROP TABLE` or `DROP INDEX`.
    fn parse_if_exists(&mut self) -> Result<bool, ParseError> {
        if self.eat_keyword("IF") {
            self.expect_keyword("EXISTS")?;
            Ok(true)
        } else {
            Ok(false)
        }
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
    fn arithmetic_precedence_mul_binds_tighter_than_add() {
        // `1 + 2 * 3` parses as `1 + (2 * 3)`, not `(1 + 2) * 3`.
        let expr = parse_expression("1 + 2 * 3").unwrap();
        assert!(matches!(
            expr,
            Expr::Binary {
                op: BinaryOp::Add,
                ..
            }
        ));
        if let Expr::Binary { right, .. } = expr {
            assert!(matches!(
                *right,
                Expr::Binary {
                    op: BinaryOp::Mul,
                    ..
                }
            ));
        }
        // The mirror: `1 * 2 + 3` parses as `(1 * 2) + 3`.
        let expr = parse_expression("1 * 2 + 3").unwrap();
        assert!(matches!(
            expr,
            Expr::Binary {
                op: BinaryOp::Add,
                ..
            }
        ));
        if let Expr::Binary { left, .. } = expr {
            assert!(matches!(
                *left,
                Expr::Binary {
                    op: BinaryOp::Mul,
                    ..
                }
            ));
        }
        // Comparison binds tighter than `AND`: `a > 1 AND b < 2` is
        // `(a > 1) AND (b < 2)`.
        let expr = parse_expression("a > 1 AND b < 2").unwrap();
        assert!(matches!(
            expr,
            Expr::Binary {
                op: BinaryOp::And,
                ..
            }
        ));
        if let Expr::Binary { left, right, .. } = expr {
            assert!(matches!(
                *left,
                Expr::Binary {
                    op: BinaryOp::Gt,
                    ..
                }
            ));
            assert!(matches!(
                *right,
                Expr::Binary {
                    op: BinaryOp::Lt,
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
    fn select_star_with_where_order_and_limit() {
        let statement = parse_statement(
            "SELECT * FROM users WHERE age >= 18 ORDER BY name DESC LIMIT 10 OFFSET 5",
        )
        .unwrap();
        let Statement::Select(select) = statement else {
            panic!("expected a SELECT statement");
        };
        assert!(!select.distinct);
        assert_eq!(select.items, vec![SelectItem::Star]);
        assert_eq!(select.from.as_ref().unwrap().name, "users");
        assert!(select.joins.is_empty());
        assert!(select.where_clause.is_some());
        assert!(select.group_by.is_empty());
        assert!(select.having.is_none());
        assert_eq!(select.order_by.len(), 1);
        assert!(select.order_by[0].descending);
        assert_eq!(select.limit, Some(Expr::Literal(Literal::Integer(10))));
        assert_eq!(select.offset, Some(Expr::Literal(Literal::Integer(5))));
    }

    #[test]
    fn select_distinct_columns_aliases_and_join() {
        let statement = parse_statement(
            "SELECT DISTINCT u.id AS user_id, count(*) AS n FROM users u \
             LEFT JOIN orders o ON o.user_id = u.id GROUP BY u.id HAVING count(*) > 1",
        )
        .unwrap();
        let Statement::Select(select) = statement else {
            panic!("expected a SELECT statement");
        };
        assert!(select.distinct);
        assert_eq!(select.items.len(), 2);
        assert_eq!(
            select.items[0],
            SelectItem::Expr {
                expr: Expr::Column {
                    table: Some("u".to_string()),
                    name: "id".to_string(),
                },
                alias: Some("user_id".to_string()),
            }
        );
        assert_eq!(select.from.as_ref().unwrap().alias.as_deref(), Some("u"));
        assert_eq!(select.joins.len(), 1);
        assert_eq!(select.joins[0].kind, JoinKind::Left);
        assert_eq!(select.joins[0].table.name, "orders");
        assert!(select.joins[0].on.is_some());
        assert_eq!(select.group_by.len(), 1);
        assert!(select.having.is_some());
    }

    #[test]
    fn select_table_star_inner_and_cross_join() {
        let statement = parse_statement(
            "SELECT u.*, name FROM users u INNER JOIN roles r ON r.id = u.role_id CROSS JOIN flags",
        )
        .unwrap();
        let Statement::Select(select) = statement else {
            panic!("expected a SELECT statement");
        };
        assert_eq!(select.items[0], SelectItem::TableStar("u".to_string()));
        assert_eq!(select.joins.len(), 2);
        assert_eq!(select.joins[0].kind, JoinKind::Inner);
        assert!(select.joins[0].on.is_some());
        assert_eq!(select.joins[1].kind, JoinKind::Cross);
        assert!(select.joins[1].on.is_none());
    }

    #[test]
    fn select_without_from_and_offset_without_limit() {
        let statement = parse_statement("SELECT 1 + 2").unwrap();
        let Statement::Select(select) = statement else {
            panic!("expected a SELECT statement");
        };
        assert!(select.from.is_none());
        assert!(select.limit.is_none());

        let statement = parse_statement("SELECT a FROM t OFFSET 3").unwrap();
        let Statement::Select(select) = statement else {
            panic!("expected a SELECT statement");
        };
        assert!(select.limit.is_none());
        assert_eq!(select.offset, Some(Expr::Literal(Literal::Integer(3))));
    }

    #[test]
    fn insert_values_single_and_multi_row() {
        let statement =
            parse_statement("INSERT INTO users (id, name) VALUES (1, 'ada'), (2, 'grace')")
                .unwrap();
        let Statement::Insert(insert) = statement else {
            panic!("expected an INSERT statement");
        };
        assert_eq!(insert.table, "users");
        assert_eq!(insert.columns, vec!["id", "name"]);
        assert_eq!(insert.rows.len(), 2);
        assert_eq!(insert.rows[0][0], Expr::Literal(Literal::Integer(1)));
        assert_eq!(
            insert.rows[0][1],
            Expr::Literal(Literal::Text("ada".to_string()))
        );
        assert!(insert.select.is_none());

        let statement = parse_statement("INSERT INTO t VALUES (NULL, ?, 1.5)").unwrap();
        let Statement::Insert(insert) = statement else {
            panic!("expected an INSERT statement");
        };
        assert!(insert.columns.is_empty());
        assert_eq!(insert.rows.len(), 1);
        assert_eq!(insert.rows[0][1], Expr::Placeholder);
    }

    #[test]
    fn insert_from_select_and_default_values() {
        let statement =
            parse_statement("INSERT INTO archive SELECT id, name FROM users WHERE active = 1")
                .unwrap();
        let Statement::Insert(insert) = statement else {
            panic!("expected an INSERT statement");
        };
        assert!(insert.rows.is_empty());
        assert!(insert.select.is_some());

        let statement = parse_statement("INSERT INTO t DEFAULT VALUES").unwrap();
        let Statement::Insert(insert) = statement else {
            panic!("expected an INSERT statement");
        };
        assert!(insert.rows.is_empty());
        assert!(insert.select.is_none());
    }

    #[test]
    fn update_sets_columns_with_where() {
        let statement =
            parse_statement("UPDATE users SET name = 'ada', score = score + 1 WHERE id = 7")
                .unwrap();
        let Statement::Update(update) = statement else {
            panic!("expected an UPDATE statement");
        };
        assert_eq!(update.table, "users");
        assert_eq!(update.assignments.len(), 2);
        assert_eq!(update.assignments[0].0, "name");
        assert_eq!(
            update.assignments[0].1,
            Expr::Literal(Literal::Text("ada".to_string()))
        );
        assert_eq!(update.assignments[1].0, "score");
        assert!(update.where_clause.is_some());

        let statement = parse_statement("UPDATE users SET active = 0").unwrap();
        let Statement::Update(update) = statement else {
            panic!("expected an UPDATE statement");
        };
        assert!(update.where_clause.is_none());
    }

    #[test]
    fn delete_with_and_without_where() {
        let statement = parse_statement("DELETE FROM users WHERE id = 3").unwrap();
        let Statement::Delete(delete) = statement else {
            panic!("expected a DELETE statement");
        };
        assert_eq!(delete.table, "users");
        assert!(delete.where_clause.is_some());

        let statement = parse_statement("DELETE FROM users").unwrap();
        let Statement::Delete(delete) = statement else {
            panic!("expected a DELETE statement");
        };
        assert!(delete.where_clause.is_none());
    }

    #[test]
    fn drop_table_and_index() {
        let statement = parse_statement("DROP TABLE IF EXISTS users").unwrap();
        assert!(matches!(
            statement,
            Statement::DropTable {
                if_exists: true,
                ..
            }
        ));
        let statement = parse_statement("DROP INDEX idx_name").unwrap();
        assert!(matches!(
            statement,
            Statement::DropIndex {
                if_exists: false,
                ..
            }
        ));
    }

    #[test]
    fn bad_statements_report_line_and_column() {
        let err = parse_statement("SELECT * FROM users WHERE").unwrap_err();
        assert_eq!((err.line, err.column), (1, 26));
        assert!(err.message.contains("expected an expression"));

        let err = parse_statement("SELECT a\nFROM t\nWHERE x =").unwrap_err();
        assert_eq!((err.line, err.column), (3, 10));

        let err = parse_statement("SELECT * FROM").unwrap_err();
        assert_eq!((err.line, err.column), (1, 14));

        let err = parse_statement("INSERT INTO t VALUES (1, 2").unwrap_err();
        assert_eq!((err.line, err.column), (1, 27));

        let err = parse_statement("DROP TABLE").unwrap_err();
        assert_eq!((err.line, err.column), (1, 11));

        assert!(parse_statement("WIBBLE").is_err());
        assert!(parse_sql("SELECT 1; DROP TABLE;").is_err());
    }

    #[test]
    fn bad_column_type_reports_position() {
        let err = parse_statement("CREATE TABLE t (id VARCHAR)").unwrap_err();
        assert_eq!((err.line, err.column), (1, 20));
    }
}
