//! Oracle → MySQL: validate the shared DDL plan and project exact values before
//! the Oracle driver can decode NUMBER as binary floating point.
use super::*;
use dbx_types::types::exact_decimal_literal;
use serde_json::Value;

pub(super) fn is_pair(source: &DatabaseType, target: &DatabaseType) -> bool {
    matches!((source, target), (DatabaseType::Oracle, DatabaseType::Mysql))
}

fn decimal_args(kind: &str) -> Option<(u8, u8)> {
    let (_, args) = kind.split_once('(')?;
    let args = args.strip_suffix(')')?;
    let (p, s) = args.split_once(',').unwrap_or((args, "0"));
    let (p, s) = (p.trim().parse().ok()?, s.trim().parse().ok()?);
    (p > 0 && p <= 65 && s <= p && s <= 30).then_some((p, s))
}

pub(super) fn mapped_type(raw: &str) -> Result<Option<String>, String> {
    let kind = raw.trim().to_ascii_uppercase();
    let base = kind.split('(').next().unwrap().trim();
    let mapped = match base {
        // Bounded compromise: 35 integer and 30 fractional digits. Check every value.
        "NUMBER" if kind == "NUMBER" => "DECIMAL(65,30)".into(),
        "NUMBER" => {
            let (p, s) = decimal_args(&kind).filter(|(p, _)| *p <= 38).ok_or_else(|| {
                format!("Unsupported Oracle {raw}: require 1 <= precision <= 38 and 0 <= scale <= min(precision, 30)")
            })?;
            if kind.contains(',') {
                format!("DECIMAL({p},{s})")
            } else {
                format!("DECIMAL({p})")
            }
        }
        "DATE" => "DATETIME".into(),
        "BLOB" => "LONGBLOB".into(),
        _ if kind.starts_with("TIMESTAMP") => {
            let fsp = match kind["TIMESTAMP".len()..].trim() {
                "" => 6,
                args => args
                    .strip_prefix('(')
                    .and_then(|v| v.strip_suffix(')'))
                    .and_then(|v| v.trim().parse::<u8>().ok())
                    .filter(|n| *n <= 6)
                    .ok_or_else(|| {
                        format!("MySQL DATETIME requires Oracle TIMESTAMP(0..6) without time zone, got {raw}")
                    })?,
            };
            format!("DATETIME({fsp})")
        }
        _ => return Ok(None),
    };
    Ok(Some(mapped))
}

pub(super) fn default_clause(column: &db::ColumnInfo, target: &str) -> Result<Option<String>, String> {
    let Some(raw) = column.column_default.as_deref().map(str::trim).filter(|s| !s.is_empty()) else { return Ok(None) };
    let unsupported = || format!("Oracle default on '{}' cannot be preserved as MySQL {target}", column.name);
    if raw.eq_ignore_ascii_case("NULL") || raw == "''" {
        if !column.is_nullable || column.is_primary_key {
            return Err(format!("Oracle NULL or empty default conflicts with NOT NULL on '{}'", column.name));
        }
        return Ok(Some("DEFAULT NULL".into()));
    }
    static STRING: std::sync::LazyLock<Regex> =
        std::sync::LazyLock::new(|| Regex::new(r"^'([^'\\\x00]|'')*'$").unwrap());
    let upper = raw.to_ascii_uppercase();
    let value = match target.split('(').next().unwrap() {
        "DATETIME" => {
            let fsp = target.strip_prefix("DATETIME").unwrap();
            match upper.as_str() {
                "SYSDATE" | "CURRENT_DATE" if fsp.is_empty() || fsp == "(0)" => "CURRENT_TIMESTAMP".into(),
                "SYSDATE" | "CURRENT_DATE" => "(CAST(CURRENT_TIMESTAMP AS DATETIME))".into(),
                "CURRENT_TIMESTAMP" | "LOCALTIMESTAMP" | "SYSTIMESTAMP" if fsp == "(6)" => {
                    "CURRENT_TIMESTAMP(6)".into()
                }
                _ if ["CURRENT_TIMESTAMP", "LOCALTIMESTAMP"].iter().any(|name| upper == format!("{name}{fsp}")) => {
                    format!("CURRENT_TIMESTAMP{fsp}")
                }
                _ => return Err(unsupported()),
            }
        }
        "VARCHAR" | "CHAR" if STRING.is_match(raw) => raw.to_owned(),
        "VARCHAR" | "CHAR" if raw.bytes().all(|b| b.is_ascii_digit()) && (raw == "0" || !raw.starts_with('0')) => {
            format!("'{raw}'")
        }
        "VARCHAR" | "CHAR" if upper == "SYS_GUID()" && length(target) >= 32 => "(UPPER(REPLACE(UUID(),'-','')))".into(),
        "TEXT" if STRING.is_match(raw) => format!("({raw})"),
        "DECIMAL" => {
            let (p, s) = decimal_args(target).ok_or_else(unsupported)?;
            exact_decimal_literal(raw, p, s).ok_or_else(unsupported)?
        }
        _ => return Err(unsupported()),
    };
    Ok(Some(format!("DEFAULT {value}")))
}

fn validate_schema_with_defaults(
    columns: &[db::ColumnInfo],
    defaults: &HashMap<String, String>,
) -> Result<u64, String> {
    let mut characters = 0u64;
    for c in columns {
        let target = mapped_type(&c.data_type)
            .map_err(|e| format!("Column '{}': {e}", c.name))?
            .unwrap_or_else(|| map_column_type(&c.data_type, &DatabaseType::Oracle, &DatabaseType::Mysql));
        if !defaults.contains_key(&c.name) {
            default_clause(c, &target)?;
        }
        // The target schema chooses the charset. Count only a provable lower
        // bound, excluding TEXT and any unknown storage overhead.
        if let Some(n) = target
            .strip_prefix("VARCHAR(")
            .or_else(|| target.strip_prefix("CHAR("))
            .and_then(|v| v.strip_suffix(')'))
            .and_then(|v| v.parse::<u32>().ok())
        {
            characters += u64::from(n);
        }
    }

    Ok(characters)
}

const CHARSET_WIDTH_SQL: &str = "SELECT cs.MAXLEN FROM information_schema.SCHEMATA s \
    JOIN information_schema.CHARACTER_SETS cs ON cs.CHARACTER_SET_NAME = s.DEFAULT_CHARACTER_SET_NAME \
    WHERE s.SCHEMA_NAME = DATABASE()";

async fn target_charset_width(state: &AppState, request: &TransferRequest) -> Option<u64> {
    let pool = ensure_transfer_pool(state, &request.target_connection_id, &request.target_database, None).await.ok()?;
    let result = execute_read_on_pool(state, &pool, CHARSET_WIDTH_SQL).await.ok()?;
    json_scalar_to_string(result.rows.first()?.first()?)?.parse().ok()
}

fn check_width(characters: u64, charset_width: u64) -> Result<(), String> {
    let minimum_bytes = characters * charset_width;
    if minimum_bytes > 65535 {
        return Err(format!("MySQL CHAR/VARCHAR columns require at least {minimum_bytes} bytes, exceeding the 65535-byte row limit. Review lengths, indexes and defaults before selecting TEXT."));
    }
    Ok(())
}

fn length(kind: &str) -> u64 {
    kind.split_once('(').and_then(|(_, args)| args.split([')', ' ']).next()?.parse().ok()).unwrap_or(0)
}

// Oracle implicitly formats DATE values assigned to character columns using
// session NLS settings. Ask Oracle for localized labels rather than assuming
// that the MySQL session uses the same locale.
async fn session_date_default(state: &AppState, pool: &str) -> Result<(String, usize), String> {
    let result = execute_read_on_pool(
        state,
        pool,
        "SELECT p.value, TO_CHAR(ADD_MONTHS(DATE '2000-01-01', m.n), 'MON') \
         FROM NLS_SESSION_PARAMETERS p CROSS JOIN (SELECT LEVEL-1 n FROM DUAL CONNECT BY LEVEL <= 12) m \
         WHERE p.parameter='NLS_DATE_FORMAT' AND EXISTS (SELECT 1 FROM NLS_SESSION_PARAMETERS \
         WHERE parameter='NLS_CALENDAR' AND value='GREGORIAN') ORDER BY m.n",
    )
    .await?;
    let format = result
        .rows
        .first()
        .and_then(|r| r.first())
        .and_then(Value::as_str)
        .ok_or("Cannot determine a Gregorian Oracle DATE format for the character default")?;
    let months = result.rows.iter().filter_map(|r| r.get(1)?.as_str()).collect::<Vec<_>>();
    date_default(format, &months)
}

fn date_default(mut format: &str, months: &[&str]) -> Result<(String, usize), String> {
    let mut parts = Vec::new();
    let mut pattern = String::new();
    let mut width = 0;
    while !format.is_empty() {
        if let Some(rest) = format.strip_prefix("MON") {
            if months.len() != 12 || months.iter().any(|s| s.is_empty() || s.contains(['\\', '\0'])) {
                return Err("Incomplete or unsupported Oracle month names".into());
            }
            if !pattern.is_empty() {
                parts.push(format!("DATE_FORMAT(CURRENT_TIMESTAMP,'{pattern}')"));
                pattern.clear();
            }
            let labels = months.iter().map(|s| quote_string_literal(s)).collect::<Vec<_>>().join(",");
            parts.push(format!("ELT(MONTH(CURRENT_DATE),{labels})"));
            width += months.iter().map(|s| s.chars().count()).max().unwrap();
            format = rest;
        } else if let Some((token, mysql, len)) = [
            ("YYYY", "%Y", 4),
            ("RRRR", "%Y", 4),
            ("HH24", "%H", 2),
            ("MM", "%m", 2),
            ("DD", "%d", 2),
            ("RR", "%y", 2),
            ("YY", "%y", 2),
            ("MI", "%i", 2),
            ("SS", "%s", 2),
        ]
        .into_iter()
        .find(|(token, _, _)| format.get(..token.len()).is_some_and(|v| v.eq_ignore_ascii_case(token)))
        {
            pattern.push_str(mysql);
            width += len;
            format = &format[token.len()..];
        } else if format.starts_with(['-', '/', ':', ' ', '.', ',']) {
            pattern.push_str(&format[..1]);
            width += 1;
            format = &format[1..];
        } else {
            return Err(format!("Unsupported Oracle DATE format near {format:?}"));
        }
    }
    if !pattern.is_empty() {
        parts.push(format!("DATE_FORMAT(CURRENT_TIMESTAMP,'{pattern}')"));
    }
    if parts.is_empty() {
        return Err("Empty Oracle DATE format".into());
    }
    Ok((format!("DEFAULT (CONCAT({}))", parts.join(",")), width))
}

#[derive(Default)]
pub(super) struct Plan {
    pub constraints: Vec<String>,
    pub defaults: HashMap<String, String>,
}

pub(super) async fn plan(
    state: &AppState,
    request: &TransferRequest,
    source_pool: &str,
    table: &str,
    columns: &mut [db::ColumnInfo],
    foreign_keys: &[db::ForeignKeyInfo],
) -> Result<Plan, String> {
    let mut defaults = HashMap::new();
    let mut date = None;
    for c in columns.iter() {
        if !c.column_default.as_deref().is_some_and(|v| v.trim().eq_ignore_ascii_case("SYSDATE")) {
            continue;
        }
        let target = map_column_type(&c.data_type, &DatabaseType::Oracle, &DatabaseType::Mysql);
        if target.starts_with("VARCHAR(") || target.starts_with("CHAR(") {
            let (clause, width) = match date {
                Some(ref value) => value,
                None => date.insert(session_date_default(state, source_pool).await?),
            };
            if length(&target) < *width as u64 {
                return Err(format!("Formatted SYSDATE exceeds width of '{}'", c.name));
            }
            defaults.insert(c.name.clone(), clause.clone());
        }
    }
    let PoolKind::Agent(client) = ensure_transfer_statement_pool(state, source_pool).await? else {
        return Err("Oracle constraint and index metadata unavailable".into());
    };
    let (indexes, constraints): (Vec<db::IndexInfo>, Vec<db::ConstraintInfo>) = {
        let mut client = client.lock().await;
        let (database, schema) = (&request.source_database, &request.source_schema);
        (
            client.list_indexes(database, schema, table, None).await?,
            client.list_constraints(database, schema, table, None).await?,
        )
    };
    let (mut definitions, protected) = index_definitions(request, columns, &indexes, foreign_keys)?;
    for constraint in &constraints {
        if let Some(check) = check_definition(constraint, columns, request.target_column_name_case)? {
            definitions.push(check);
        }
    }
    let chars = validate_schema_with_defaults(columns, &defaults)?;
    // MySQL character sets use at most four bytes per character.
    if chars > 65535 / 4 {
        let width =
            target_charset_width(state, request).await.ok_or("Cannot determine MySQL database character width")?;
        fit_varchars(columns, chars, width, &protected)?;
    }
    Ok(Plan { constraints: definitions, defaults })
}

// Oracle reports named NOT NULL constraints alongside business checks. Only
// render verified column references and literals, never the source SQL text.
fn check_definition(
    check: &db::ConstraintInfo,
    columns: &[db::ColumnInfo],
    case: TransferColumnNameCase,
) -> Result<Option<String>, String> {
    use sqlparser::{
        ast::{Expr, Value as SqlValue},
        dialect::OracleDialect,
        parser::Parser,
        tokenizer::Token,
    };

    if !check.constraint_type.eq_ignore_ascii_case("CHECK") || check.enabled == Some(false) {
        return Ok(None);
    }
    let unsupported = || format!("Cannot preserve Oracle CHECK '{}' on MySQL", check.name);
    if check.enabled != Some(true) || check.valid != Some(true) || check.deferrable == Some(true) {
        return Err(unsupported());
    }
    let dialect = OracleDialect {};
    let mut parser = Parser::new(&dialect).try_with_sql(&check.definition).map_err(|_| unsupported())?;
    let expr = parser.parse_expr().map_err(|_| unsupported())?;
    if parser.peek_token().token != Token::EOF {
        return Err(unsupported());
    }
    fn render(expr: &Expr, columns: &[db::ColumnInfo], case: TransferColumnNameCase) -> Option<String> {
        use sqlparser::ast::{BinaryOperator as Op, UnaryOperator};
        let sql = |e: &Expr| render(e, columns, case);
        Some(match expr {
            Expr::Identifier(id) => {
                let name = if id.quote_style.is_some() { id.value.clone() } else { id.value.to_ascii_uppercase() };
                let target = case.apply(&name);
                columns.iter().find(|c| c.name == target)?;
                quote_identifier(&target, &DatabaseType::Mysql)
            }
            Expr::Value(v) => match &v.value {
                SqlValue::SingleQuotedString(text) if !text.is_empty() && !text.contains(['\\', '\0']) => {
                    quote_string_literal(text)
                }
                SqlValue::Number(n, false) => exact_decimal_literal(n, 65, 30)?,
                _ => return None,
            },
            Expr::IsNotNull(e) => format!("{} IS NOT NULL", sql(e)?),
            Expr::IsNull(e) => format!("{} IS NULL", sql(e)?),
            Expr::Nested(e) => format!("({})", sql(e)?),
            Expr::InList { expr, list, negated } if !list.is_empty() => {
                let items = list.iter().map(sql).collect::<Option<Vec<_>>>()?;
                format!("{} {}IN ({})", sql(expr)?, if *negated { "NOT " } else { "" }, items.join(", "))
            }
            Expr::Between { expr, negated, low, high } => {
                format!("{} {}BETWEEN {} AND {}", sql(expr)?, if *negated { "NOT " } else { "" }, sql(low)?, sql(high)?)
            }
            Expr::BinaryOp { left, op, right }
                if matches!(op, Op::And | Op::Or | Op::Eq | Op::NotEq | Op::Gt | Op::GtEq | Op::Lt | Op::LtEq) =>
            {
                format!("({} {op} {})", sql(left)?, sql(right)?)
            }
            Expr::UnaryOp { op: UnaryOperator::Minus, expr } if matches!(expr.as_ref(), Expr::Value(_)) => {
                format!("-{}", sql(expr)?)
            }
            _ => return None,
        })
    }
    let condition = render(&expr, columns, case).ok_or_else(unsupported)?;
    if let Expr::IsNotNull(e) = &expr {
        let key = render(e, columns, case).ok_or_else(unsupported)?;
        if columns
            .iter()
            .any(|c| (!c.is_nullable || c.is_primary_key) && quote_identifier(&c.name, &DatabaseType::Mysql) == key)
        {
            return Ok(None);
        }
    }
    let name = quote_identifier(&check.name, &DatabaseType::Mysql);
    Ok(Some(format!("CONSTRAINT {name} CHECK ({condition}) ENFORCED")))
}

pub(super) fn index_definitions(
    request: &TransferRequest,
    columns: &mut [db::ColumnInfo],
    indexes: &[db::IndexInfo],
    foreign_keys: &[db::ForeignKeyInfo],
) -> Result<(Vec<String>, HashSet<String>), String> {
    let mut protected: HashSet<_> = foreign_keys.iter().map(|fk| request.target_column_name(&fk.column)).collect();
    let mut definitions = Vec::new();
    for index in indexes {
        if index.columns.is_empty()
            || index.filter.is_some()
            || index.index_type.as_deref().is_some_and(|k| !matches!(k, "NORMAL" | "FUNCTION-BASED NORMAL"))
        {
            return Err(format!("Unsupported Oracle index '{}'", index.name));
        }
        let mut parts = Vec::new();
        for (i, key) in index.columns.iter().enumerate() {
            // A descending simple Oracle key is exposed as the expression
            // "COLUMN". Only accept identifiers resolved against real columns.
            let name = if index.key_is_expression.get(i) == Some(&true) {
                key.trim()
                    .strip_prefix('"')
                    .and_then(|v| v.strip_suffix('"'))
                    .ok_or_else(|| format!("Unsupported Oracle index expression in '{}'", index.name))?
                    .replace("\"\"", "\"")
            } else {
                key.clone()
            };
            let name = request.target_column_name(&name);
            if !columns.iter().any(|c| c.name == name) {
                return Err(format!("Unknown column in Oracle index '{}'", index.name));
            }
            protected.insert(name.clone());
            let mut part = quote_identifier(&name, &DatabaseType::Mysql);
            if index.key_directions.get(i).is_some_and(|d| d.eq_ignore_ascii_case("DESC")) {
                part.push_str(" DESC");
            }
            parts.push(part);
        }
        if index.is_primary {
            definitions.push(format!("PRIMARY KEY ({})", parts.join(", ")));
        } else {
            let unique = if index.is_unique { "UNIQUE " } else { "" };
            let visibility = if index.visibility.as_deref() == Some("INVISIBLE") { " INVISIBLE" } else { "" };
            definitions.push(format!(
                "{unique}KEY {} ({}){visibility}",
                quote_identifier(&index.name, &DatabaseType::Mysql),
                parts.join(", ")
            ));
        }
    }
    for c in columns {
        if c.is_primary_key || c.is_unique || protected.contains(&c.name) {
            if c.data_type.to_ascii_uppercase().starts_with("NVARCHAR2(") {
                c.data_type = format!("VARCHAR({})", length(&c.data_type));
            }
            if mysql_type_needs_key_prefix(&map_column_type(&c.data_type, &DatabaseType::Oracle, &DatabaseType::Mysql))
            {
                return Err(format!("Cannot preserve the full Oracle key on '{}'", c.name));
            }
        }
    }
    Ok((definitions, protected))
}

fn fit_varchars(
    columns: &mut [db::ColumnInfo],
    mut chars: u64,
    width: u64,
    protected: &HashSet<String>,
) -> Result<(), String> {
    // Only change a column if its declared payload alone proves the row
    // cannot fit. The server decides cases dependent on record overhead.
    let mut candidates: Vec<_> = columns
        .iter_mut()
        .filter(|c| {
            !c.is_primary_key
                && !c.is_unique
                && !protected.contains(&c.name)
                && c.column_default.is_none()
                && c.data_type.to_ascii_uppercase().starts_with("VARCHAR2(")
                && length(&c.data_type) * width <= 65535
        })
        .collect();
    candidates.sort_by_key(|c| std::cmp::Reverse(length(&c.data_type)));
    for c in candidates {
        if chars * width <= 65535 {
            break;
        }
        chars -= length(&c.data_type);
        c.data_type = "TEXT".into();
    }
    check_width(chars, width)
}

pub(super) fn create_error(error: String) -> String {
    if !error.contains("Row size too large") {
        return error;
    }
    if error.contains("65535") {
        format!("MySQL 65535-byte row limit exceeded. Check target charset and VARCHAR widths. {error}")
    } else if error.contains("stored inline") {
        format!("InnoDB inline record limit exceeded. Check page size, row format and inline fields. {error}")
    } else {
        error
    }
}

#[derive(Debug)]
enum NumberTarget {
    Decimal(u8, u8, bool),
    Integer(i128, i128),
}

impl NumberTarget {
    fn parse(target: &str) -> Option<Self> {
        let unsigned = target.split_whitespace().any(|s| s == "UNSIGNED" || s == "ZEROFILL");
        let base = target.split([' ', '(']).next()?;
        let bits = match base {
            "TINYINT" => 8,
            "SMALLINT" => 16,
            "MEDIUMINT" => 24,
            "INT" | "INTEGER" => 32,
            "BIGINT" => 64,
            "DECIMAL" | "NUMERIC" => {
                let kind = target.split_once(')').map(|(ty, _)| format!("{ty})"))?;
                let (p, s) = decimal_args(&kind)?;
                return Some(Self::Decimal(p, s, unsigned));
            }
            _ => return None,
        };
        let limit = 1i128 << (bits - 1);
        Some(if unsigned { Self::Integer(0, 2 * limit - 1) } else { Self::Integer(-limit, limit - 1) })
    }

    fn literal(&self, value: &str) -> Option<String> {
        match *self {
            Self::Decimal(p, s, unsigned) => {
                exact_decimal_literal(value, p, s).filter(|v| !unsigned || !v.starts_with('-'))
            }
            Self::Integer(min, max) => {
                let text = exact_decimal_literal(value, 20, 0)?;
                (min..=max).contains(&text.parse().ok()?).then_some(text)
            }
        }
    }
}

pub(super) struct Projection {
    pub sql: String,
    dates: Vec<(usize, String)>,
    numbers: Vec<(usize, String, String, NumberTarget)>,
    blobs: Vec<(usize, String, usize)>,
}

pub(super) fn projection(
    columns: &[db::ColumnInfo],
    names: &[String],
    targets: &[db::ColumnInfo],
) -> Result<Projection, String> {
    let mut expressions = Vec::new();
    let mut dates = Vec::new();
    let mut numbers = Vec::new();
    let mut blobs = Vec::new();
    for (index, (column, name)) in columns.iter().zip(names).enumerate() {
        let quoted = quote_identifier(&column.name, &DatabaseType::Oracle);
        let Some(mapped) = mapped_type(&column.data_type)? else {
            expressions.push(quoted);
            continue;
        };
        let target = targets
            .iter()
            .find(|c| c.name.eq_ignore_ascii_case(name))
            .ok_or_else(|| format!("Missing MySQL column '{name}'"))?
            .data_type
            .to_ascii_uppercase();
        if mapped == "LONGBLOB" {
            let limit = match target.as_str() {
                "TINYBLOB" => 255,
                "BLOB" => 65535,
                "MEDIUMBLOB" => 16777215,
                "LONGBLOB" => u32::MAX as usize,
                _ => return Err(format!("Oracle BLOB '{name}' requires a binary large object target")),
            };
            blobs.push((index, name.clone(), limit));
            expressions.push(quoted);
        } else if mapped.starts_with("DECIMAL") {
            let domain = NumberTarget::parse(&target)
                .ok_or_else(|| format!("Unsupported exact Oracle NUMBER destination for '{name}': {target}"))?;
            numbers.push((index, name.clone(), target, domain));
            expressions.push(format!("TO_CHAR({quoted}, 'TM9', 'NLS_NUMERIC_CHARACTERS=''.,''') AS {quoted}"));
        } else {
            let fsp = |ty: &str| match ty {
                "DATETIME" => Some(0),
                _ => ty.strip_prefix("DATETIME(")?.strip_suffix(')')?.parse::<u8>().ok(),
            };
            let precision = fsp(&mapped).unwrap();
            if !fsp(&target).is_some_and(|n| n >= precision) {
                return Err(format!("Oracle column '{name}' requires {mapped}, got {target}"));
            }
            dates.push((index, name.clone()));
            let fraction = if precision == 0 { String::new() } else { format!(".FF{precision}") };
            expressions.push(format!("TO_CHAR({quoted}, 'YYYY-MM-DD HH24:MI:SS{fraction} AD', 'NLS_CALENDAR=GREGORIAN NLS_DATE_LANGUAGE=American') AS {quoted}"));
        }
    }
    Ok(Projection { sql: expressions.join(", "), dates, numbers, blobs })
}

impl Projection {
    pub(super) fn normalize(&self, rows: &mut [Vec<Value>], offset: u64) -> Result<(), String> {
        for (row_index, row) in rows.iter_mut().enumerate() {
            for (index, name, limit) in &self.blobs {
                let value = row.get(*index);
                if value.is_some_and(Value::is_null) {
                    continue;
                }
                let hex =
                    value.and_then(Value::as_str).and_then(|s| s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")));
                if !hex.is_some_and(|s| {
                    s.len() % 2 == 0 && s.len() / 2 <= *limit && s.bytes().all(|b| b.is_ascii_hexdigit())
                }) {
                    return Err(format!(
                        "Row {}, column '{name}': invalid or oversized Oracle BLOB",
                        offset + row_index as u64 + 1
                    ));
                }
            }
            for (index, name) in &self.dates {
                let error = || {
                    format!("Row {}, column '{name}': date outside MySQL DATETIME range", offset + row_index as u64 + 1)
                };
                let cell = row.get_mut(*index).ok_or_else(error)?;
                if cell.is_null() {
                    continue;
                }
                let Value::String(text) = cell else { return Err(error()) };
                // MySQL 8 accepts four-digit AD years 0001..0999 in full datetime
                // literals. Preserve leading zeroes and never translate a BC date.
                if !text.ends_with(" AD")
                    || !text.get(..4).is_some_and(|year| year != "0000" && year.bytes().all(|b| b.is_ascii_digit()))
                {
                    return Err(error());
                }
                text.truncate(text.len() - 3);
            }
            for (index, name, target, domain) in &self.numbers {
                let error = || {
                    format!(
                        "Row {}, column '{name}': exact Oracle NUMBER cannot be represented as {target}",
                        offset + row_index as u64 + 1
                    )
                };
                let cell = row.get_mut(*index).ok_or_else(error)?;
                if cell.is_null() {
                    continue;
                }
                let literal = cell.as_str().and_then(|v| domain.literal(v)).ok_or_else(error)?;
                *cell = Value::Number(literal.parse().map_err(|_| error())?);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
