//! Named placeholders in SQL, compiled to PostgreSQL positional parameters.
//!
//! ```text
//! {{customer_id}}                       text, no default
//! {{min_amount:numeric=100}}            typed, with a default
//! {{status:text=ACTIVE|Order status}}   typed, default, and a form label
//! ```
//!
//! [`compile`] replaces every placeholder with `$N` (one index per distinct
//! name, in order of first appearance) and returns the parameter list.
//! Values are never spliced into the SQL text: they are bound as typed
//! parameters by the executor.
//!
//! The scanner understands enough SQL lexing to leave placeholder-looking
//! text alone inside `-- line comments`, nested `/* block comments */`,
//! `'string literals'` (including `E'...'` escapes), `"quoted identifiers"`
//! and `$tag$ dollar-quoted $tag$` bodies.

use std::collections::BTreeMap;
use std::fmt;

/// Type of a placeholder; decides the input widget, validation and the
/// PostgreSQL type the parameter is sent as.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ParamType {
    Text,
    Int,
    Numeric,
    Float,
    Bool,
    Date,
    Uuid,
}

impl ParamType {
    pub const ALL: [ParamType; 7] = [
        Self::Text,
        Self::Int,
        Self::Numeric,
        Self::Float,
        Self::Bool,
        Self::Date,
        Self::Uuid,
    ];

    /// Accepts the canonical names plus common SQL spellings.
    pub fn from_name(name: &str) -> Option<Self> {
        Some(match name.trim().to_ascii_lowercase().as_str() {
            "text" | "string" | "varchar" => Self::Text,
            "int" | "integer" | "int8" | "bigint" | "int4" => Self::Int,
            "numeric" | "decimal" => Self::Numeric,
            "float" | "float8" | "double" | "double precision" => Self::Float,
            "bool" | "boolean" => Self::Bool,
            "date" => Self::Date,
            "uuid" => Self::Uuid,
            _ => return None,
        })
    }

    /// Canonical placeholder spelling.
    pub fn name(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Int => "int",
            Self::Numeric => "numeric",
            Self::Float => "float",
            Self::Bool => "bool",
            Self::Date => "date",
            Self::Uuid => "uuid",
        }
    }

    /// The PostgreSQL type the parameter is declared and sent as.
    pub fn pg_type(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Int => "int8",
            Self::Numeric => "numeric",
            Self::Float => "float8",
            Self::Bool => "bool",
            Self::Date => "date",
            Self::Uuid => "uuid",
        }
    }

    /// Hint shown in an empty input field.
    pub fn hint(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Int => "integer",
            Self::Numeric => "exact decimal, e.g. 12.50",
            Self::Float => "number, e.g. 0.75",
            Self::Bool => "true / false",
            Self::Date => "YYYY-MM-DD",
            Self::Uuid => "xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx",
        }
    }

    /// An empty input field is sent as NULL (every type but text and bool).
    pub fn empty_is_null(self) -> bool {
        !matches!(self, Self::Text | Self::Bool)
    }

    pub fn is_numeric(self) -> bool {
        matches!(self, Self::Int | Self::Numeric | Self::Float)
    }

    /// Parse user input. Text is taken as typed (empty = `''`); for the
    /// other types an empty (or all-blank) input is SQL `NULL`, except
    /// `bool`, which always needs a value.
    pub fn parse_value(self, input: &str) -> Result<ParamValue, String> {
        let s = input.trim();
        if s.is_empty() {
            return match self {
                Self::Text => Ok(ParamValue::Text(input.to_owned())),
                Self::Bool => Err("expected true or false".into()),
                _ => Ok(ParamValue::Null),
            };
        }
        match self {
            // Text keeps its whitespace: it may be significant.
            Self::Text => Ok(ParamValue::Text(input.to_owned())),
            Self::Int => s
                .parse::<i64>()
                .map(ParamValue::Int)
                .map_err(|_| format!("\"{s}\" is not a whole number")),
            Self::Numeric => normalize_decimal(s).map(ParamValue::Numeric),
            Self::Float => s
                .parse::<f64>()
                .map(ParamValue::Float)
                .map_err(|_| format!("\"{s}\" is not a number")),
            Self::Bool => parse_bool(s)
                .map(ParamValue::Bool)
                .ok_or_else(|| format!("\"{s}\" is not true or false")),
            Self::Date => parse_date(s).map(ParamValue::Date),
            Self::Uuid => parse_uuid(s).map(ParamValue::Uuid),
        }
    }
}

impl fmt::Display for ParamType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// A validated parameter value, ready to be bound.
#[derive(Debug, Clone, PartialEq)]
pub enum ParamValue {
    Null,
    Text(String),
    Int(i64),
    /// Canonical plain decimal: optional `-`, digits, optional `.digits`.
    Numeric(String),
    Float(f64),
    Bool(bool),
    /// Days since 2000-01-01 (PostgreSQL's date epoch).
    Date(i32),
    Uuid([u8; 16]),
}

/// One distinct placeholder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Placeholder {
    pub name: String,
    pub ty: ParamType,
    /// Raw default text (validated against `ty`).
    pub default: Option<String>,
    /// Form label; falls back to the name.
    pub label: Option<String>,
    /// 1-based `$N` index.
    pub index: usize,
}

impl Placeholder {
    pub fn label(&self) -> &str {
        self.label.as_deref().unwrap_or(&self.name)
    }

    /// Initial text of the input field.
    pub fn initial_input(&self) -> String {
        match (&self.default, self.ty) {
            (Some(d), _) => d.clone(),
            (None, ParamType::Bool) => "false".into(),
            (None, _) => String::new(),
        }
    }
}

/// SQL with `$1..$N` plus the parameters, indexed by `$N - 1`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompiledQuery {
    pub sql: String,
    pub params: Vec<Placeholder>,
}

impl CompiledQuery {
    /// Validate and convert form inputs (keyed by placeholder name; missing
    /// entries use the default). Returns every invalid field at once.
    pub fn bind(
        &self,
        inputs: &BTreeMap<String, String>,
    ) -> Result<Vec<ParamValue>, Vec<(String, String)>> {
        let mut values = Vec::with_capacity(self.params.len());
        let mut errors = Vec::new();
        for p in &self.params {
            let input = inputs
                .get(&p.name)
                .cloned()
                .unwrap_or_else(|| p.initial_input());
            match p.ty.parse_value(&input) {
                Ok(v) => values.push(v),
                Err(e) => errors.push((p.name.clone(), e)),
            }
        }
        if errors.is_empty() {
            Ok(values)
        } else {
            Err(errors)
        }
    }
}

/// A template that can't be compiled; `line`/`column` are 1-based.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TemplateError {
    pub message: String,
    pub line: usize,
    pub column: usize,
}

impl fmt::Display for TemplateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "line {}, column {}: {}",
            self.line, self.column, self.message
        )
    }
}

impl std::error::Error for TemplateError {}

fn error_at(text: &str, offset: usize, message: impl Into<String>) -> TemplateError {
    let before = &text[..offset.min(text.len())];
    let line = before.matches('\n').count() + 1;
    let column = before
        .rfind('\n')
        .map_or(before, |i| &before[i + 1..])
        .chars()
        .count()
        + 1;
    TemplateError {
        message: message.into(),
        line,
        column,
    }
}

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || b >= 0x80
}

fn is_ident_char(b: u8) -> bool {
    is_ident_start(b) || b.is_ascii_digit() || b == b'$'
}

/// Placeholder being collected; the type may be implied by a later use.
struct Pending {
    name: String,
    ty: Option<ParamType>,
    default: Option<String>,
    label: Option<String>,
    offset: usize,
}

/// Compile a template. See the module docs for the syntax.
pub fn compile(template: &str) -> Result<CompiledQuery, TemplateError> {
    let b = template.as_bytes();
    let len = b.len();
    let mut out = String::with_capacity(len);
    let mut copied = 0;
    let mut pending: Vec<Pending> = Vec::new();
    let mut i = 0;

    while i < len {
        match b[i] {
            b'-' if b.get(i + 1) == Some(&b'-') => {
                i = template[i..].find('\n').map_or(len, |n| i + n);
            }
            b'/' if b.get(i + 1) == Some(&b'*') => {
                // PostgreSQL block comments nest.
                let mut depth = 1;
                i += 2;
                while i < len && depth > 0 {
                    if b[i] == b'/' && b.get(i + 1) == Some(&b'*') {
                        depth += 1;
                        i += 2;
                    } else if b[i] == b'*' && b.get(i + 1) == Some(&b'/') {
                        depth -= 1;
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
            }
            b'\'' => {
                let escapes =
                    i > 0 && matches!(b[i - 1], b'E' | b'e') && (i < 2 || !is_ident_char(b[i - 2]));
                i += 1;
                while i < len {
                    match b[i] {
                        b'\\' if escapes => i += 2,
                        b'\'' if b.get(i + 1) == Some(&b'\'') => i += 2,
                        b'\'' => break,
                        _ => i += 1,
                    }
                }
                i += 1;
            }
            b'"' => {
                i += 1;
                while i < len {
                    if b[i] == b'"' {
                        if b.get(i + 1) == Some(&b'"') {
                            i += 2;
                            continue;
                        }
                        break;
                    }
                    i += 1;
                }
                i += 1;
            }
            b'$' if i == 0 || !is_ident_char(b[i - 1]) => {
                if b.get(i + 1).is_some_and(u8::is_ascii_digit) {
                    let end = (i + 1..len)
                        .find(|&j| !b[j].is_ascii_digit())
                        .unwrap_or(len);
                    return Err(error_at(
                        template,
                        i,
                        format!(
                            "positional parameter {} is not supported here; use a named placeholder like {{{{name:int}}}}",
                            &template[i..end]
                        ),
                    ));
                }
                // Dollar quote: $$ or $tag$ (tag = identifier without `$`).
                let mut j = i + 1;
                if j < len && is_ident_start(b[j]) {
                    j += 1;
                    while j < len && (is_ident_start(b[j]) || b[j].is_ascii_digit()) {
                        j += 1;
                    }
                }
                if b.get(j) == Some(&b'$') {
                    let tag = &template[i..=j];
                    i = template[j + 1..]
                        .find(tag)
                        .map_or(len, |n| j + 1 + n + tag.len());
                } else {
                    i += 1;
                }
            }
            b'{' if b.get(i + 1) == Some(&b'{') => {
                let Some(close) = template[i + 2..].find("}}") else {
                    return Err(error_at(
                        template,
                        i,
                        "unterminated placeholder: missing }}",
                    ));
                };
                let inner = &template[i + 2..i + 2 + close];
                if inner.contains('\n') {
                    return Err(error_at(
                        template,
                        i,
                        "unterminated placeholder: missing }} on the same line",
                    ));
                }
                let index = declare(template, i, inner, &mut pending)?;
                out.push_str(&template[copied..i]);
                out.push('$');
                out.push_str(&index.to_string());
                i += 2 + close + 2;
                copied = i;
            }
            _ => i += 1,
        }
    }
    out.push_str(&template[copied.min(len)..]);

    let mut params = Vec::with_capacity(pending.len());
    for (n, p) in pending.into_iter().enumerate() {
        let ty = p.ty.unwrap_or(ParamType::Text);
        if let Some(d) = &p.default
            && let Err(e) = ty.parse_value(d)
        {
            return Err(error_at(
                template,
                p.offset,
                format!("invalid default for {}: {e}", p.name),
            ));
        }
        params.push(Placeholder {
            name: p.name,
            ty,
            default: p.default,
            label: p.label,
            index: n + 1,
        });
    }
    Ok(CompiledQuery { sql: out, params })
}

/// Parse `name[:type][=default][|label]` and merge it into `pending`;
/// returns the 1-based parameter index.
fn declare(
    template: &str,
    offset: usize,
    inner: &str,
    pending: &mut Vec<Pending>,
) -> Result<usize, TemplateError> {
    let err = |m: String| error_at(template, offset, m);
    let (head, label) = match inner.split_once('|') {
        Some((h, l)) => (h, Some(l.trim().to_owned()).filter(|l| !l.is_empty())),
        None => (inner, None),
    };
    let (decl, default) = match head.split_once('=') {
        Some((d, v)) => (d, Some(v.trim().to_owned())),
        None => (head, None),
    };
    let (name, ty) = match decl.split_once(':') {
        Some((n, t)) => {
            let t = t.trim();
            let ty = ParamType::from_name(t).ok_or_else(|| {
                err(format!(
                    "unknown type \"{t}\" in placeholder {}; use one of: {}",
                    n.trim(),
                    ParamType::ALL.map(ParamType::name).join(", ")
                ))
            })?;
            (n.trim(), Some(ty))
        }
        None => (decl.trim(), None),
    };
    let valid_name = name
        .bytes()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == b'_')
        && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_');
    if !valid_name {
        return Err(err(if name.is_empty() {
            "empty placeholder name".to_owned()
        } else {
            format!(
                "invalid placeholder name \"{name}\": use letters, digits and _ (not starting with a digit)"
            )
        }));
    }

    if let Some(pos) = pending.iter().position(|p| p.name == name) {
        let p = &mut pending[pos];
        match (p.ty, ty) {
            (Some(a), Some(b)) if a != b => {
                return Err(err(format!(
                    "placeholder {name} is used as both {a} and {b}"
                )));
            }
            (None, Some(b)) => p.ty = Some(b),
            _ => {}
        }
        match (&p.default, default) {
            (Some(a), Some(b)) if *a != b => {
                return Err(err(format!(
                    "placeholder {name} has two different defaults (\"{a}\" and \"{b}\")"
                )));
            }
            (None, Some(b)) => p.default = Some(b),
            _ => {}
        }
        if p.label.is_none() {
            p.label = label;
        }
        Ok(pos + 1)
    } else {
        pending.push(Pending {
            name: name.to_owned(),
            ty,
            default,
            label,
            offset,
        });
        Ok(pending.len())
    }
}

// ---- value parsing ------------------------------------------------------------

fn parse_bool(s: &str) -> Option<bool> {
    match s.to_ascii_lowercase().as_str() {
        "true" | "t" | "yes" | "y" | "on" | "1" => Some(true),
        "false" | "f" | "no" | "n" | "off" | "0" => Some(false),
        _ => None,
    }
}

/// Validate a decimal (`-12.50`, `.5`, `1e3`) and rewrite it without an
/// exponent, keeping its scale.
pub fn normalize_decimal(s: &str) -> Result<String, String> {
    let bad = || format!("\"{s}\" is not a decimal number");
    let (negative, body) = match s.as_bytes().first() {
        Some(b'-') => (true, &s[1..]),
        Some(b'+') => (false, &s[1..]),
        _ => (false, s),
    };
    let (mantissa, exp) = match body.find(['e', 'E']) {
        Some(i) => {
            let e: i32 = body[i + 1..].parse().map_err(|_| bad())?;
            if e.abs() > 1000 {
                return Err(format!("\"{s}\": exponent out of range"));
            }
            (&body[..i], e)
        }
        None => (body, 0),
    };
    let (int, frac) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    if (int.is_empty() && frac.is_empty())
        || !int.bytes().all(|c| c.is_ascii_digit())
        || !frac.bytes().all(|c| c.is_ascii_digit())
    {
        return Err(bad());
    }
    let digits = format!("{int}{frac}");
    let point = int.len() as i64 + i64::from(exp);
    let scale = (frac.len() as i64 - i64::from(exp)).max(0) as usize;
    let (int_part, frac_part) = if point <= 0 {
        (
            String::new(),
            format!("{}{digits}", "0".repeat((-point) as usize)),
        )
    } else if point as usize >= digits.len() {
        (
            format!("{digits}{}", "0".repeat(point as usize - digits.len())),
            String::new(),
        )
    } else {
        let (a, b) = digits.split_at(point as usize);
        (a.to_owned(), b.to_owned())
    };
    let int_part = int_part.trim_start_matches('0');
    let int_part = if int_part.is_empty() { "0" } else { int_part };
    let mut frac_part = frac_part;
    frac_part.truncate(scale.max(frac_part.trim_end_matches('0').len()));
    while frac_part.len() < scale {
        frac_part.push('0');
    }
    let is_zero = int_part == "0" && frac_part.bytes().all(|c| c == b'0');
    let mut out = String::new();
    if negative && !is_zero {
        out.push('-');
    }
    out.push_str(int_part);
    if !frac_part.is_empty() {
        out.push('.');
        out.push_str(&frac_part);
    }
    Ok(out)
}

/// Days from 1970-01-01 to `y-m-d` (proleptic Gregorian).
pub fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = i64::from(m);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Days between 1970-01-01 and 2000-01-01.
pub const PG_EPOCH_DAYS: i64 = 10_957;

fn parse_date(s: &str) -> Result<i32, String> {
    let bad = || format!("\"{s}\" is not a date (YYYY-MM-DD)");
    let mut parts = s.splitn(3, '-');
    let (Some(y), Some(m), Some(d)) = (parts.next(), parts.next(), parts.next()) else {
        return Err(bad());
    };
    if y.len() < 4 || m.is_empty() || m.len() > 2 || d.is_empty() || d.len() > 2 {
        return Err(bad());
    }
    let y: i64 = y.parse().map_err(|_| bad())?;
    let m: u32 = m.parse().map_err(|_| bad())?;
    let d: u32 = d.parse().map_err(|_| bad())?;
    let leap = (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
    let month_days = match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return Err(bad()),
    };
    if !(1..=9999).contains(&y) || d == 0 || d > month_days {
        return Err(bad());
    }
    Ok((days_from_civil(y, m, d) - PG_EPOCH_DAYS) as i32)
}

fn parse_uuid(s: &str) -> Result<[u8; 16], String> {
    let bad = || format!("\"{s}\" is not a UUID");
    let t = s
        .strip_prefix('{')
        .and_then(|x| x.strip_suffix('}'))
        .unwrap_or(s);
    let hex: Vec<u8> = t.bytes().filter(|&c| c != b'-').collect();
    let hyphens = t.len() - hex.len();
    if hex.len() != 32 || !(hyphens == 0 || (hyphens == 4 && is_canonical_uuid(t))) {
        return Err(bad());
    }
    let mut out = [0u8; 16];
    for (k, pair) in hex.chunks(2).enumerate() {
        let h = std::str::from_utf8(pair).map_err(|_| bad())?;
        out[k] = u8::from_str_radix(h, 16).map_err(|_| bad())?;
    }
    Ok(out)
}

fn is_canonical_uuid(t: &str) -> bool {
    let groups: Vec<usize> = t.split('-').map(str::len).collect();
    groups == [8, 4, 4, 4, 12]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(c: &CompiledQuery) -> Vec<(&str, ParamType, Option<&str>, usize)> {
        c.params
            .iter()
            .map(|p| (p.name.as_str(), p.ty, p.default.as_deref(), p.index))
            .collect()
    }

    #[test]
    fn basic_placeholder_defaults_to_text() {
        let c = compile("SELECT * FROM t WHERE id = {{customer_id}}").unwrap();
        assert_eq!(c.sql, "SELECT * FROM t WHERE id = $1");
        assert_eq!(names(&c), [("customer_id", ParamType::Text, None, 1)]);
    }

    #[test]
    fn typed_placeholders_with_defaults_and_labels() {
        let c = compile(
            "SELECT * FROM orders WHERE total >= {{min_amount:numeric=100}} \
             AND status = {{ status : text = ACTIVE | Order status }} \
             AND created_at > {{created_after:date}} \
             AND archived = {{include_archived:bool=false}} \
             LIMIT {{limit_rows:int=50}}",
        )
        .unwrap();
        assert_eq!(
            c.sql,
            "SELECT * FROM orders WHERE total >= $1 AND status = $2 AND created_at > $3 \
             AND archived = $4 LIMIT $5"
        );
        assert_eq!(
            names(&c),
            [
                ("min_amount", ParamType::Numeric, Some("100"), 1),
                ("status", ParamType::Text, Some("ACTIVE"), 2),
                ("created_after", ParamType::Date, None, 3),
                ("include_archived", ParamType::Bool, Some("false"), 4),
                ("limit_rows", ParamType::Int, Some("50"), 5),
            ]
        );
        assert_eq!(c.params[1].label(), "Order status");
        assert_eq!(c.params[0].label(), "min_amount");
        assert_eq!(c.params[2].ty.pg_type(), "date");
        assert_eq!(c.params[4].ty.pg_type(), "int8");
    }

    #[test]
    fn reused_names_share_one_index() {
        let c = compile("WHERE a = {{id:int}} OR b = {{id:int}} OR c = {{other}} OR d = {{id}}")
            .unwrap();
        assert_eq!(c.sql, "WHERE a = $1 OR b = $1 OR c = $2 OR d = $1");
        assert_eq!(
            names(&c),
            [
                ("id", ParamType::Int, None, 1),
                ("other", ParamType::Text, None, 2)
            ]
        );
        // A bare first use takes the type declared later.
        let c = compile("{{x}} + {{x:float=1.5}}").unwrap();
        assert_eq!(c.sql, "$1 + $1");
        assert_eq!(names(&c), [("x", ParamType::Float, Some("1.5"), 1)]);
    }

    #[test]
    fn ignores_strings_comments_and_quoted_text() {
        let sql = "SELECT '{{not_me}}', 'it''s {{nope}}', E'\\' {{esc}}', \"{{col}}\" -- {{comment}}\n\
                   /* {{block}} /* nested {{deep}} */ still {{comment}} */ \
                   $${{dollar}}$$, $fn$ {{tagged}} $fn$, {{real:int}}";
        let c = compile(sql).unwrap();
        assert_eq!(names(&c), [("real", ParamType::Int, None, 1)]);
        assert!(c.sql.ends_with("$fn$ {{tagged}} $fn$, $1"));
        assert!(c.sql.contains("'{{not_me}}'"));
        assert!(c.sql.contains("-- {{comment}}\n"));
    }

    #[test]
    fn identifiers_with_dollar_are_not_dollar_quotes() {
        let c = compile("SELECT a$b, {{x:int}} FROM t$1").unwrap();
        assert_eq!(c.sql, "SELECT a$b, $1 FROM t$1");
    }

    #[test]
    fn syntax_and_type_errors() {
        let e = compile("SELECT 1\nWHERE x = {{bad:money}}").unwrap_err();
        assert_eq!((e.line, e.column), (2, 11));
        assert!(e.message.contains("unknown type \"money\""), "{e}");

        let e = compile("SELECT {{x:int").unwrap_err();
        assert!(e.message.contains("unterminated"), "{e}");
        assert!(compile("SELECT {{x\n}}").is_err());

        let e = compile("SELECT {{}}").unwrap_err();
        assert!(e.message.contains("empty placeholder name"));
        assert!(compile("SELECT {{1abc}}").is_err());
        assert!(compile("SELECT {{a-b}}").is_err());

        let e = compile("{{x:int}} {{x:text}}").unwrap_err();
        assert!(e.message.contains("both int and text"), "{e}");
        let e = compile("{{x:int=1}} {{x:int=2}}").unwrap_err();
        assert!(e.message.contains("two different defaults"), "{e}");

        let e = compile("SELECT {{n:int=abc}}").unwrap_err();
        assert!(e.message.contains("invalid default for n"), "{e}");
        assert!(compile("SELECT {{d:date=2024-02-30}}").is_err());
        assert!(compile("SELECT {{b:bool=maybe}}").is_err());

        let e = compile("SELECT $1, {{x}}").unwrap_err();
        assert!(e.message.contains("positional parameter $1"), "{e}");
    }

    #[test]
    fn no_placeholders_is_fine() {
        let c = compile("SELECT 1 -- {{x}}").unwrap();
        assert_eq!(c.sql, "SELECT 1 -- {{x}}");
        assert!(c.params.is_empty());
    }

    #[test]
    fn bind_validates_and_uses_defaults() {
        let c =
            compile("{{a:int=5}} {{b:numeric}} {{c:bool}} {{d:date}} {{e:uuid}} {{f}}").unwrap();
        let mut inputs = BTreeMap::new();
        inputs.insert("b".to_owned(), "1.50".to_owned());
        inputs.insert("d".to_owned(), "2000-01-02".to_owned());
        inputs.insert(
            "e".to_owned(),
            "{A0EEBC99-9C0B-4EF8-BB6D-6BB9BD380A11}".to_owned(),
        );
        let v = c.bind(&inputs).unwrap();
        assert_eq!(v[0], ParamValue::Int(5));
        assert_eq!(v[1], ParamValue::Numeric("1.50".into()));
        assert_eq!(v[2], ParamValue::Bool(false));
        assert_eq!(v[3], ParamValue::Date(1));
        assert!(matches!(v[4], ParamValue::Uuid(u) if u[0] == 0xa0 && u[15] == 0x11));
        // Empty text is the empty string; empty dates/numbers are NULL.
        assert_eq!(v[5], ParamValue::Text(String::new()));
        assert_eq!(ParamType::Date.parse_value(" "), Ok(ParamValue::Null));
        assert_eq!(ParamType::Int.parse_value(""), Ok(ParamValue::Null));

        inputs.insert("a".to_owned(), "1.5".to_owned());
        inputs.insert("e".to_owned(), "not-a-uuid".to_owned());
        let errors = c.bind(&inputs).unwrap_err();
        assert_eq!(
            errors.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>(),
            ["a", "e"]
        );
    }

    #[test]
    fn decimal_normalization() {
        for (input, want) in [
            ("100", "100"),
            ("-12.50", "-12.50"),
            ("+.5", "0.5"),
            ("007.10", "7.10"),
            ("1e3", "1000"),
            ("1.5e-3", "0.0015"),
            ("-0.00", "0.00"),
            ("12.", "12"),
        ] {
            assert_eq!(normalize_decimal(input).as_deref(), Ok(want), "{input}");
        }
        for bad in ["", ".", "1.2.3", "abc", "1e", "--1", "1e99999"] {
            assert!(normalize_decimal(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn dates_and_uuids() {
        assert_eq!(parse_date("2000-01-01"), Ok(0));
        assert_eq!(parse_date("1999-12-31"), Ok(-1));
        assert_eq!(parse_date("2024-02-29"), Ok(8825));
        assert!(parse_date("2023-02-29").is_err());
        assert!(parse_date("24-01-01").is_err());
        assert!(parse_uuid("a0eebc999c0b4ef8bb6d6bb9bd380a11").is_ok());
        assert!(parse_uuid("a0eebc99-9c0b4ef8-bb6d-6bb9-bd380a11").is_err());
        assert!(parse_uuid("a0eebc99").is_err());
    }
}
