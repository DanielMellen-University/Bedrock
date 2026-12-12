//! SQL syntax tree: the statements and expressions the parser produces.
//!
//! This is only the tree. The executor (a later backlog item) walks it to
//! read and write B-tree pages; the parser only has to build it faithfully.

/// A column type. Bedrock stores exactly these four types.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataType {
    Integer,
    Real,
    Text,
    Blob,
}

/// A literal value in SQL text.
#[derive(Debug, Clone, PartialEq)]
pub enum Literal {
    Integer(i64),
    Real(f64),
    Text(String),
    Blob(Vec<u8>),
    Null,
    Boolean(bool),
}

/// A binary operator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinaryOp {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Concat,
    Eq,
    NotEq,
    Lt,
    LtEq,
    Gt,
    GtEq,
    And,
    Or,
}

/// A unary operator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnaryOp {
    Neg,
    Pos,
    Not,
}

/// An expression: a value, a column, a call, or a combination of those.
#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    Literal(Literal),
    Column {
        table: Option<String>,
        name: String,
    },
    Placeholder,
    Function {
        name: String,
        args: Vec<Expr>,
        distinct: bool,
        star: bool,
    },
    Unary {
        op: UnaryOp,
        expr: Box<Expr>,
    },
    Binary {
        op: BinaryOp,
        left: Box<Expr>,
        right: Box<Expr>,
    },
    IsNull {
        expr: Box<Expr>,
        negated: bool,
    },
    InList {
        expr: Box<Expr>,
        values: Vec<Expr>,
        negated: bool,
    },
    Between {
        expr: Box<Expr>,
        low: Box<Expr>,
        high: Box<Expr>,
        negated: bool,
    },
    Like {
        expr: Box<Expr>,
        pattern: Box<Expr>,
        negated: bool,
    },
}

impl Expr {
    /// The literal `NULL`.
    pub fn null() -> Expr {
        Expr::Literal(Literal::Null)
    }

    /// A plain column reference with no table qualifier.
    pub fn column(name: &str) -> Expr {
        Expr::Column {
            table: None,
            name: name.to_string(),
        }
    }

    /// The direct sub-expressions, in source order.
    pub fn children(&self) -> Vec<&Expr> {
        match self {
            Expr::Literal(_) | Expr::Column { .. } | Expr::Placeholder => Vec::new(),
            Expr::Function { args, .. } => args.iter().collect(),
            Expr::Unary { expr, .. } | Expr::IsNull { expr, .. } => vec![expr],
            Expr::Binary { left, right, .. } => vec![left, right],
            Expr::InList { expr, values, .. } => {
                std::iter::once(&**expr).chain(values.iter()).collect()
            }
            Expr::Between {
                expr, low, high, ..
            } => vec![expr, low, high],
            Expr::Like { expr, pattern, .. } => vec![expr, pattern],
        }
    }

    /// A copy of this expression with each direct sub-expression replaced by
    /// `f` of it. The first error stops the walk.
    pub fn map_children<E>(&self, f: &mut impl FnMut(&Expr) -> Result<Expr, E>) -> Result<Expr, E> {
        let mut boxed = |expr: &Expr| f(expr).map(Box::new);
        Ok(match self {
            Expr::Literal(_) | Expr::Column { .. } | Expr::Placeholder => self.clone(),
            Expr::Function {
                name,
                args,
                distinct,
                star,
            } => Expr::Function {
                name: name.clone(),
                args: args.iter().map(&mut *f).collect::<Result<_, E>>()?,
                distinct: *distinct,
                star: *star,
            },
            Expr::Unary { op, expr } => Expr::Unary {
                op: *op,
                expr: boxed(expr)?,
            },
            Expr::Binary { op, left, right } => Expr::Binary {
                op: *op,
                left: boxed(left)?,
                right: boxed(right)?,
            },
            Expr::IsNull { expr, negated } => Expr::IsNull {
                expr: boxed(expr)?,
                negated: *negated,
            },
            Expr::InList {
                expr,
                values,
                negated,
            } => Expr::InList {
                expr: boxed(expr)?,
                values: values.iter().map(&mut *f).collect::<Result<_, E>>()?,
                negated: *negated,
            },
            Expr::Between {
                expr,
                low,
                high,
                negated,
            } => Expr::Between {
                expr: boxed(expr)?,
                low: boxed(low)?,
                high: boxed(high)?,
                negated: *negated,
            },
            Expr::Like {
                expr,
                pattern,
                negated,
            } => Expr::Like {
                expr: boxed(expr)?,
                pattern: boxed(pattern)?,
                negated: *negated,
            },
        })
    }
}

/// One column in a `CREATE TABLE` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct ColumnDef {
    pub name: String,
    pub data_type: DataType,
    pub primary_key: bool,
    pub not_null: bool,
    pub unique: bool,
    pub default: Option<Expr>,
}

impl ColumnDef {
    /// A column with no constraints and no default.
    pub fn new(name: &str, data_type: DataType) -> ColumnDef {
        ColumnDef {
            name: name.to_string(),
            data_type,
            primary_key: false,
            not_null: false,
            unique: false,
            default: None,
        }
    }
}

/// One item in a `SELECT` list.
#[derive(Debug, Clone, PartialEq)]
pub enum SelectItem {
    /// `*`: every column of every table in the query.
    Star,
    /// `table.*`: every column of one table.
    TableStar(String),
    /// An expression, optionally with an `AS` alias.
    Expr { expr: Expr, alias: Option<String> },
}

/// A table in a `FROM` clause, optionally with an alias.
#[derive(Debug, Clone, PartialEq)]
pub struct TableRef {
    pub name: String,
    pub alias: Option<String>,
}

impl TableRef {
    /// The name the query uses for this table: its alias, or its real name.
    pub fn effective_name(&self) -> &str {
        self.alias.as_deref().unwrap_or(&self.name)
    }
}

/// The kind of a join.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinKind {
    Inner,
    Left,
    Cross,
}

/// One `JOIN ... ON ...` clause.
#[derive(Debug, Clone, PartialEq)]
pub struct Join {
    pub kind: JoinKind,
    pub table: TableRef,
    /// The `ON` condition. `None` for `CROSS JOIN`, which has no condition.
    pub on: Option<Expr>,
}

/// One `ORDER BY` term.
#[derive(Debug, Clone, PartialEq)]
pub struct OrderBy {
    pub expr: Expr,
    pub descending: bool,
}

/// A `SELECT` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct Select {
    pub distinct: bool,
    pub items: Vec<SelectItem>,
    pub from: Option<TableRef>,
    pub joins: Vec<Join>,
    pub where_clause: Option<Expr>,
    pub group_by: Vec<Expr>,
    pub having: Option<Expr>,
    pub order_by: Vec<OrderBy>,
    pub limit: Option<Expr>,
    pub offset: Option<Expr>,
}

/// A `CREATE TABLE` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct CreateTable {
    pub name: String,
    pub if_not_exists: bool,
    pub columns: Vec<ColumnDef>,
    pub primary_key: Vec<String>,
    pub unique_keys: Vec<Vec<String>>,
}

/// A `CREATE INDEX` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct CreateIndex {
    pub unique: bool,
    pub name: String,
    pub if_not_exists: bool,
    pub table: String,
    pub columns: Vec<String>,
}

/// An `INSERT` statement: rows, or a `SELECT` that supplies the rows.
#[derive(Debug, Clone, PartialEq)]
pub struct Insert {
    pub table: String,
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Expr>>,
    pub select: Option<Box<Select>>,
}

/// An `UPDATE` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct Update {
    pub table: String,
    pub assignments: Vec<(String, Expr)>,
    pub where_clause: Option<Expr>,
}

/// A `DELETE` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct Delete {
    pub table: String,
    pub where_clause: Option<Expr>,
}

/// One parsed SQL statement.
#[derive(Debug, Clone, PartialEq)]
pub enum Statement {
    CreateTable(CreateTable),
    CreateIndex(CreateIndex),
    Insert(Insert),
    Select(Box<Select>),
    Update(Update),
    Delete(Delete),
    DropTable { name: String, if_exists: bool },
    DropIndex { name: String, if_exists: bool },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn column_def_defaults_have_no_constraints() {
        let col = ColumnDef::new("id", DataType::Integer);
        assert!(!col.primary_key && !col.not_null && !col.unique);
        assert_eq!(col.default, None);
    }

    #[test]
    fn table_ref_uses_alias_when_present() {
        let plain = TableRef {
            name: "users".to_string(),
            alias: None,
        };
        assert_eq!(plain.effective_name(), "users");
        let aliased = TableRef {
            name: "users".to_string(),
            alias: Some("u".to_string()),
        };
        assert_eq!(aliased.effective_name(), "u");
    }

    fn expr(sql: &str) -> Expr {
        match crate::parser::parse_statement(&format!("SELECT {sql}")).unwrap() {
            Statement::Select(select) => match select.items.into_iter().next().unwrap() {
                SelectItem::Expr { expr, .. } => expr,
                other => panic!("expected an expression, got {other:?}"),
            },
            other => panic!("expected a SELECT, got {other:?}"),
        }
    }

    #[test]
    fn children_lists_direct_sub_expressions_in_order() {
        assert!(expr("1").children().is_empty());
        assert!(expr("a").children().is_empty());
        assert_eq!(expr("a + 1").children(), [&expr("a"), &expr("1")]);
        assert_eq!(expr("f(a, b)").children(), [&expr("a"), &expr("b")]);
        assert_eq!(expr("count(*)").children().len(), 0);
        assert_eq!(expr("a IN (1, 2, 3)").children().len(), 4);
        assert_eq!(expr("a BETWEEN 1 AND 2").children().len(), 3);
        assert_eq!(expr("a LIKE 'x%'").children().len(), 2);
        assert_eq!(expr("NOT a").children(), [&expr("a")]);
        assert_eq!(expr("a IS NULL").children(), [&expr("a")]);
    }

    #[test]
    fn map_children_rebuilds_each_shape() {
        let mut to_zero = |_: &Expr| Ok::<_, ()>(Expr::Literal(Literal::Integer(0)));
        for (sql, expected) in [
            ("a + b", "0 + 0"),
            ("-a", "-0"),
            ("f(a, b)", "f(0, 0)"),
            ("a IN (b, c)", "0 IN (0, 0)"),
            ("a NOT BETWEEN b AND c", "0 NOT BETWEEN 0 AND 0"),
            ("a NOT LIKE b", "0 NOT LIKE 0"),
            ("a IS NOT NULL", "0 IS NOT NULL"),
        ] {
            assert_eq!(
                expr(sql).map_children(&mut to_zero).unwrap(),
                expr(expected)
            );
        }
        assert_eq!(expr("a").map_children(&mut to_zero).unwrap(), expr("a"));
    }

    #[test]
    fn map_children_stops_at_the_first_error() {
        let mut calls = 0;
        let result = expr("a + b").map_children(&mut |_: &Expr| {
            calls += 1;
            Err::<Expr, _>("stop")
        });
        assert_eq!(result, Err("stop"));
        assert_eq!(calls, 1);
    }
}
