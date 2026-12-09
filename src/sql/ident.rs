//! Identifier and literal quoting that mirrors PostgreSQL's own
//! `quote_ident()` / `quote_literal()` rules.

/// PostgreSQL's maximum identifier length in bytes (`NAMEDATALEN - 1`).
pub const MAX_IDENTIFIER_BYTES: usize = 63;

/// Keywords that cannot be used as bare identifiers (reserved,
/// type/function-name and column-name categories of `kwlist.h`). Unreserved
/// keywords are fine unquoted, exactly like `quote_ident()` treats them.
const KEYWORDS: &[&str] = &[
    // reserved
    "all",
    "analyse",
    "analyze",
    "and",
    "any",
    "array",
    "as",
    "asc",
    "asymmetric",
    "both",
    "case",
    "cast",
    "check",
    "collate",
    "column",
    "constraint",
    "create",
    "current_catalog",
    "current_date",
    "current_role",
    "current_time",
    "current_timestamp",
    "current_user",
    "default",
    "deferrable",
    "desc",
    "distinct",
    "do",
    "else",
    "end",
    "except",
    "false",
    "fetch",
    "for",
    "foreign",
    "from",
    "grant",
    "group",
    "having",
    "in",
    "initially",
    "intersect",
    "into",
    "lateral",
    "leading",
    "limit",
    "localtime",
    "localtimestamp",
    "not",
    "null",
    "offset",
    "on",
    "only",
    "or",
    "order",
    "placing",
    "primary",
    "references",
    "returning",
    "select",
    "session_user",
    "some",
    "symmetric",
    "system_user",
    "table",
    "then",
    "to",
    "trailing",
    "true",
    "union",
    "unique",
    "user",
    "using",
    "variadic",
    "when",
    "where",
    "window",
    "with",
    // type / function names
    "authorization",
    "binary",
    "collation",
    "concurrently",
    "cross",
    "current_schema",
    "freeze",
    "full",
    "ilike",
    "inner",
    "is",
    "isnull",
    "join",
    "left",
    "like",
    "natural",
    "notnull",
    "outer",
    "overlaps",
    "right",
    "similar",
    "tablesample",
    "verbose",
    // column names
    "between",
    "bigint",
    "bit",
    "boolean",
    "char",
    "character",
    "coalesce",
    "dec",
    "decimal",
    "exists",
    "extract",
    "float",
    "greatest",
    "grouping",
    "inout",
    "int",
    "integer",
    "interval",
    "json",
    "json_array",
    "json_arrayagg",
    "json_exists",
    "json_object",
    "json_objectagg",
    "json_query",
    "json_scalar",
    "json_serialize",
    "json_table",
    "json_value",
    "least",
    "merge_action",
    "national",
    "nchar",
    "none",
    "normalize",
    "nullif",
    "numeric",
    "out",
    "overlay",
    "position",
    "precision",
    "real",
    "row",
    "setof",
    "smallint",
    "substring",
    "time",
    "timestamp",
    "treat",
    "trim",
    "values",
    "varchar",
    "xmlattributes",
    "xmlconcat",
    "xmlelement",
    "xmlexists",
    "xmlforest",
    "xmlnamespaces",
    "xmlparse",
    "xmlpi",
    "xmlroot",
    "xmlserialize",
    "xmltable",
];

fn is_keyword(s: &str) -> bool {
    KEYWORDS.contains(&s)
}

/// Quote an identifier only when PostgreSQL requires it: anything that is
/// not `[a-z_][a-z0-9_]*`, or that is a non-unreserved keyword.
pub fn quote_ident(ident: &str) -> String {
    let mut chars = ident.chars();
    let safe = match chars.next() {
        Some(c) if c.is_ascii_lowercase() || c == '_' => {
            chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        }
        _ => false,
    } && !is_keyword(ident);

    if safe {
        ident.to_owned()
    } else {
        format!("\"{}\"", ident.replace('"', "\"\""))
    }
}

/// `schema.name`, each part quoted as needed.
pub fn qualified(schema: &str, name: &str) -> String {
    format!("{}.{}", quote_ident(schema), quote_ident(name))
}

/// Role name for `GRANT ... TO`; `None` is `PUBLIC`.
pub fn quote_role(role: Option<&str>) -> String {
    match role {
        Some(r) => quote_ident(r),
        None => "PUBLIC".to_owned(),
    }
}

/// SQL string literal. Uses `E'...'` when backslashes are present so the
/// result is correct regardless of `standard_conforming_strings`.
pub fn quote_literal(value: &str) -> String {
    if value.contains('\\') {
        format!("E'{}'", value.replace('\\', "\\\\").replace('\'', "''"))
    } else {
        format!("'{}'", value.replace('\'', "''"))
    }
}

/// `base` + `suffix`, truncating `base` (on a UTF-8 boundary) so the result
/// fits in PostgreSQL's 63-byte identifier limit instead of being silently
/// truncated by the server (which could produce colliding names).
pub fn identifier_with_suffix(base: &str, suffix: &str) -> String {
    let budget = MAX_IDENTIFIER_BYTES.saturating_sub(suffix.len());
    let mut end = base.len().min(budget);
    while !base.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{}", &base[..end], suffix)
}

/// Turn a `key=value` storage-parameter string from `reloptions` into
/// `key = 'value'`, which is accepted for every parameter type.
pub fn format_reloption(option: &str) -> String {
    match option.split_once('=') {
        Some((key, value)) => format!("{key} = {}", quote_literal(value)),
        None => option.to_owned(),
    }
}

/// Pick a dollar-quote tag that does not occur in `body`.
pub fn dollar_quote_tag(body: &str) -> String {
    let mut n = 0;
    loop {
        let tag = if n == 0 {
            "$reorder$".to_owned()
        } else {
            format!("$reorder{n}$")
        };
        if !body.contains(&tag) {
            return tag;
        }
        n += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_identifiers_stay_bare() {
        assert_eq!(quote_ident("users"), "users");
        assert_eq!(quote_ident("_col_1"), "_col_1");
        // unreserved keywords don't need quotes
        assert_eq!(quote_ident("name"), "name");
        assert_eq!(quote_ident("data"), "data");
    }

    #[test]
    fn reserved_keywords_are_quoted() {
        for kw in [
            "user",
            "order",
            "select",
            "table",
            "group",
            "timestamp",
            "check",
        ] {
            assert_eq!(quote_ident(kw), format!("\"{kw}\""));
        }
    }

    #[test]
    fn special_characters_and_case_are_quoted() {
        assert_eq!(quote_ident("UserId"), "\"UserId\"");
        assert_eq!(quote_ident("1col"), "\"1col\"");
        assert_eq!(quote_ident("has space"), "\"has space\"");
        assert_eq!(quote_ident("dollar$"), "\"dollar$\"");
        assert_eq!(quote_ident("we\"ird"), "\"we\"\"ird\"");
        assert_eq!(quote_ident("ünïcode"), "\"ünïcode\"");
        assert_eq!(quote_ident(""), "\"\"");
    }

    #[test]
    fn qualified_names() {
        assert_eq!(qualified("public", "user"), "public.\"user\"");
        assert_eq!(qualified("My Schema", "t"), "\"My Schema\".t");
    }

    #[test]
    fn literals() {
        assert_eq!(quote_literal("it's"), "'it''s'");
        assert_eq!(quote_literal(r"a\b"), r"E'a\\b'");
        assert_eq!(quote_literal(""), "''");
    }

    #[test]
    fn suffix_respects_identifier_limit() {
        let long = "x".repeat(80);
        let out = identifier_with_suffix(&long, "__reorder_new");
        assert_eq!(out.len(), MAX_IDENTIFIER_BYTES);
        assert!(out.ends_with("__reorder_new"));

        // multi-byte characters are never split
        let long_utf8 = "é".repeat(40); // 80 bytes
        let out = identifier_with_suffix(&long_utf8, "_tmp");
        assert!(out.len() <= MAX_IDENTIFIER_BYTES);
        assert!(out.ends_with("_tmp"));

        assert_eq!(identifier_with_suffix("short", "_tmp"), "short_tmp");
    }

    #[test]
    fn reloptions() {
        assert_eq!(format_reloption("fillfactor=70"), "fillfactor = '70'");
        assert_eq!(
            format_reloption("toast.autovacuum_enabled=false"),
            "toast.autovacuum_enabled = 'false'"
        );
    }

    #[test]
    fn dollar_tags_avoid_collisions() {
        assert_eq!(dollar_quote_tag("select 1"), "$reorder$");
        assert_eq!(dollar_quote_tag("x $reorder$ y"), "$reorder1$");
    }
}
