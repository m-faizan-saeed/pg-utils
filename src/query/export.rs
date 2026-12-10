//! Result exports: CSV, Markdown and JSON.
//!
//! All three take the rows as displayed (filtered and sorted), so what you
//! see is what you get.

use serde_json::{Map, Value};

use super::decode::{Cell, ColumnStyle};
use super::executor::ResultColumn;

/// RFC 4180 CSV with a header row and CRLF line ends. NULL is an empty
/// field; an empty string is `""`, so the two stay distinguishable.
pub fn to_csv<'a>(columns: &[ResultColumn], rows: impl Iterator<Item = &'a [Cell]>) -> String {
    fn field(out: &mut String, s: &str, quote_empty: bool) {
        if (quote_empty && s.is_empty())
            || s.contains([',', '"', '\n', '\r'])
            || s.starts_with(' ')
            || s.ends_with(' ')
        {
            out.push('"');
            out.push_str(&s.replace('"', "\"\""));
            out.push('"');
        } else {
            out.push_str(s);
        }
    }
    let mut out = String::new();
    for (i, c) in columns.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        field(&mut out, &c.name, true);
    }
    out.push_str("\r\n");
    for row in rows {
        for (i, cell) in row.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            if let Some(t) = &cell.text {
                field(&mut out, t, true);
            }
        }
        out.push_str("\r\n");
    }
    out
}

/// GitHub-flavoured Markdown table. Numbers are right-aligned; `|` is
/// escaped and line breaks become `<br>`; NULL is shown as *NULL*.
pub fn to_markdown<'a>(columns: &[ResultColumn], rows: impl Iterator<Item = &'a [Cell]>) -> String {
    fn esc(s: &str) -> String {
        s.replace('\\', "\\\\")
            .replace('|', "\\|")
            .replace("\r\n", "<br>")
            .replace(['\n', '\r'], "<br>")
    }
    let mut out = String::from("|");
    for c in columns {
        out.push(' ');
        out.push_str(&esc(&c.name));
        out.push_str(" |");
    }
    out.push_str("\n|");
    for c in columns {
        out.push_str(if c.style == ColumnStyle::Number {
            " ---: |"
        } else {
            " --- |"
        });
    }
    out.push('\n');
    for row in rows {
        out.push('|');
        for cell in row {
            out.push(' ');
            match &cell.text {
                Some(t) => out.push_str(&esc(t)),
                None => out.push_str("*NULL*"),
            }
            out.push_str(" |");
        }
        out.push('\n');
    }
    out
}

/// Pretty-printed JSON array of objects, keys in column order. Duplicate
/// column names get a `_2`, `_3`, ... suffix. Integers, exact-in-f64 numbers,
/// booleans and json/jsonb values keep their JSON types; everything else
/// (including numerics that would lose precision) is a string.
pub fn to_json<'a>(columns: &[ResultColumn], rows: impl Iterator<Item = &'a [Cell]>) -> String {
    let mut keys: Vec<String> = Vec::with_capacity(columns.len());
    for c in columns {
        let mut key = c.name.clone();
        let mut n = 2;
        while keys.contains(&key) {
            key = format!("{}_{n}", c.name);
            n += 1;
        }
        keys.push(key);
    }
    let array: Vec<Value> = rows
        .map(|row| {
            let mut obj = Map::new();
            for ((key, col), cell) in keys.iter().zip(columns).zip(row) {
                obj.insert(key.clone(), json_value(col.style, cell));
            }
            Value::Object(obj)
        })
        .collect();
    serde_json::to_string_pretty(&Value::Array(array)).unwrap_or_else(|_| "[]".into())
}

fn json_value(style: ColumnStyle, cell: &Cell) -> Value {
    let Some(text) = &cell.text else {
        return Value::Null;
    };
    match style {
        ColumnStyle::Number => {
            if let Ok(i) = text.parse::<i64>() {
                return Value::from(i);
            }
            // Only when the float prints back to exactly the same text.
            if let Ok(f) = text.parse::<f64>()
                && f.is_finite()
                && f.to_string() == *text
                && let Some(n) = serde_json::Number::from_f64(f)
            {
                return Value::Number(n);
            }
            Value::String(text.clone())
        }
        ColumnStyle::Bool => match text.as_str() {
            "true" => Value::Bool(true),
            "false" => Value::Bool(false),
            _ => Value::String(text.clone()),
        },
        ColumnStyle::Json => {
            serde_json::from_str(text).unwrap_or_else(|_| Value::String(text.clone()))
        }
        ColumnStyle::Mono | ColumnStyle::Text => Value::String(text.clone()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn col(name: &str, style: ColumnStyle) -> ResultColumn {
        ResultColumn {
            name: name.into(),
            type_name: String::new(),
            style,
        }
    }

    fn cell(s: Option<&str>) -> Cell {
        Cell {
            text: s.map(str::to_owned),
            num: None,
        }
    }

    fn sample() -> (Vec<ResultColumn>, Vec<Vec<Cell>>) {
        (
            vec![
                col("id", ColumnStyle::Number),
                col("note", ColumnStyle::Text),
                col("ok", ColumnStyle::Bool),
                col("doc", ColumnStyle::Json),
                col("id", ColumnStyle::Number),
            ],
            vec![
                vec![
                    cell(Some("1")),
                    cell(Some("a, \"b\"\nc")),
                    cell(Some("true")),
                    cell(Some("{\"k\": [1, 2]}")),
                    cell(Some("12345678901234567890.5")),
                ],
                vec![
                    cell(Some("2")),
                    cell(Some("")),
                    cell(None),
                    cell(None),
                    cell(Some("0.25")),
                ],
            ],
        )
    }

    #[test]
    fn csv_quotes_and_nulls() {
        let (cols, rows) = sample();
        let csv = to_csv(&cols, rows.iter().map(Vec::as_slice));
        assert_eq!(
            csv,
            "id,note,ok,doc,id\r\n\
             1,\"a, \"\"b\"\"\nc\",true,\"{\"\"k\"\": [1, 2]}\",12345678901234567890.5\r\n\
             2,\"\",,,0.25\r\n"
        );
    }

    #[test]
    fn markdown_escapes() {
        let cols = vec![col("a|b", ColumnStyle::Text), col("n", ColumnStyle::Number)];
        let rows = [vec![cell(Some("x|y\nz")), cell(None)]];
        assert_eq!(
            to_markdown(&cols, rows.iter().map(Vec::as_slice)),
            "| a\\|b | n |\n| --- | ---: |\n| x\\|y<br>z | *NULL* |\n"
        );
    }

    #[test]
    fn json_types_and_duplicate_keys() {
        let (cols, rows) = sample();
        let json = to_json(&cols, rows.iter().map(Vec::as_slice));
        let v: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v[0]["id"], Value::from(1));
        assert_eq!(v[0]["ok"], Value::Bool(true));
        assert_eq!(v[0]["doc"]["k"][1], Value::from(2));
        // Too precise for f64: kept as a string.
        assert_eq!(v[0]["id_2"], Value::from("12345678901234567890.5"));
        assert_eq!(v[1]["id_2"], Value::from(0.25));
        assert_eq!(v[1]["ok"], Value::Null);
        assert_eq!(v[1]["note"], Value::from(""));
        // Column order is preserved.
        assert!(json.find("\"note\"").unwrap() < json.find("\"ok\"").unwrap());
    }
}
