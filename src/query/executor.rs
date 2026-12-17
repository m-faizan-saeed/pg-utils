//! Runs a compiled query with typed parameters and decodes the result.
//!
//! Each run is one transaction on a dedicated session:
//!
//! ```text
//! BEGIN [READ ONLY]; PREPARE (typed); BIND; EXECUTE (row limit); COMMIT
//! ```
//!
//! Parameters are bound in PostgreSQL's binary format by [`ParamValue`]'s
//! `ToSql` implementation, never interpolated into the SQL text. Results are
//! fetched through a portal with a row limit, so a huge result set stops at
//! the limit on the server instead of being streamed and discarded.

use std::error::Error;
use std::time::{Duration, Instant};

use bytes::BytesMut;
use futures_util::StreamExt;
use tokio_postgres::types::{FromSql, IsNull, ToSql, Type, to_sql_checked};
use tokio_postgres::{Client, GenericClient};

use super::decode::{self, Cell, ColumnStyle};
use super::template::{ParamType, ParamValue};
use crate::db::format_pg_error;

/// Rows fetched when the request doesn't say otherwise.
pub const DEFAULT_MAX_ROWS: usize = 10_000;
/// Upper bound for the per-tab row limit.
pub const MAX_ROWS_LIMIT: usize = 500_000;

/// A query run requested by a dashboard tab.
#[derive(Debug, Clone)]
pub struct QueryRequest {
    /// Tab that asked; results are routed back to it.
    pub tab: u64,
    /// Unique per run; used for cancellation and to drop stale results.
    pub request: u64,
    /// SQL with `$1..$N`.
    pub sql: String,
    pub types: Vec<ParamType>,
    pub params: Vec<ParamValue>,
    /// Run inside `BEGIN TRANSACTION READ ONLY`.
    pub read_only: bool,
    pub max_rows: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResultColumn {
    pub name: String,
    pub type_name: String,
    pub style: ColumnStyle,
}

#[derive(Debug, Clone)]
pub struct QueryOutput {
    pub columns: Vec<ResultColumn>,
    pub rows: Vec<Vec<Cell>>,
    /// More rows were available than `max_rows`.
    pub truncated: bool,
    /// Row count reported by the server (`INSERT 0 5` -> 5), when complete.
    pub rows_affected: Option<u64>,
    pub elapsed: Duration,
    pub read_only: bool,
}

pub fn pg_type(ty: ParamType) -> Type {
    match ty {
        ParamType::Text => Type::TEXT,
        ParamType::Int => Type::INT8,
        ParamType::Numeric => Type::NUMERIC,
        ParamType::Float => Type::FLOAT8,
        ParamType::Bool => Type::BOOL,
        ParamType::Date => Type::DATE,
        ParamType::Uuid => Type::UUID,
    }
}

impl ToSql for ParamValue {
    fn to_sql(
        &self,
        ty: &Type,
        out: &mut BytesMut,
    ) -> Result<IsNull, Box<dyn Error + Sync + Send>> {
        let expected = match self {
            ParamValue::Null => return Ok(IsNull::Yes),
            ParamValue::Text(_) => Type::TEXT,
            ParamValue::Int(_) => Type::INT8,
            ParamValue::Numeric(_) => Type::NUMERIC,
            ParamValue::Float(_) => Type::FLOAT8,
            ParamValue::Bool(_) => Type::BOOL,
            ParamValue::Date(_) => Type::DATE,
            ParamValue::Uuid(_) => Type::UUID,
        };
        if *ty != expected {
            return Err(format!("parameter declared as {ty} but given a {expected} value").into());
        }
        match self {
            ParamValue::Null => unreachable!("handled above"),
            ParamValue::Text(s) => out.extend_from_slice(s.as_bytes()),
            ParamValue::Int(v) => out.extend_from_slice(&v.to_be_bytes()),
            ParamValue::Numeric(s) => encode_numeric(s, out)?,
            ParamValue::Float(v) => out.extend_from_slice(&v.to_be_bytes()),
            ParamValue::Bool(v) => out.extend_from_slice(&[u8::from(*v)]),
            ParamValue::Date(v) => out.extend_from_slice(&v.to_be_bytes()),
            ParamValue::Uuid(v) => out.extend_from_slice(v),
        }
        Ok(IsNull::No)
    }

    fn accepts(_ty: &Type) -> bool {
        // The concrete type is checked in `to_sql`.
        true
    }

    to_sql_checked!();
}

/// Binary NUMERIC from a canonical decimal (`-123.4500`): base-10000
/// digit groups, weight of the first group, sign and display scale.
pub fn encode_numeric(
    canonical: &str,
    out: &mut BytesMut,
) -> Result<(), Box<dyn Error + Sync + Send>> {
    let (negative, body) = match canonical.strip_prefix('-') {
        Some(b) => (true, b),
        None => (false, canonical),
    };
    let (int, frac) = body.split_once('.').unwrap_or((body, ""));
    if int.is_empty() || !int.bytes().chain(frac.bytes()).all(|c| c.is_ascii_digit()) {
        return Err(format!("invalid numeric value \"{canonical}\"").into());
    }
    let dscale = u16::try_from(frac.len()).map_err(|_| "numeric scale too large")?;
    let int_pad = (4 - int.len() % 4) % 4;
    let frac_pad = (4 - frac.len() % 4) % 4;
    let digits_text = format!("{}{int}{frac}{}", "0".repeat(int_pad), "0".repeat(frac_pad));
    let mut groups: Vec<i16> = digits_text
        .as_bytes()
        .chunks(4)
        .map(|c| c.iter().fold(0i16, |acc, d| acc * 10 + i16::from(d - b'0')))
        .collect();
    let mut weight = ((int.len() + int_pad) / 4) as i32 - 1;
    while groups.first() == Some(&0) {
        groups.remove(0);
        weight -= 1;
    }
    while groups.last() == Some(&0) {
        groups.pop();
    }
    let (weight, sign) = if groups.is_empty() {
        (0, 0x0000u16)
    } else {
        (weight, if negative { 0x4000 } else { 0x0000 })
    };
    let ndigits = i16::try_from(groups.len()).map_err(|_| "numeric value too long")?;
    let weight = i16::try_from(weight).map_err(|_| "numeric value out of range")?;
    out.extend_from_slice(&ndigits.to_be_bytes());
    out.extend_from_slice(&weight.to_be_bytes());
    out.extend_from_slice(&sign.to_be_bytes());
    out.extend_from_slice(&dscale.to_be_bytes());
    for g in groups {
        out.extend_from_slice(&g.to_be_bytes());
    }
    Ok(())
}

/// Accepts any column type and keeps the raw bytes for [`decode`].
struct RawCell<'a>(Option<&'a [u8]>);

impl<'a> FromSql<'a> for RawCell<'a> {
    fn from_sql(_ty: &Type, raw: &'a [u8]) -> Result<Self, Box<dyn Error + Sync + Send>> {
        Ok(Self(Some(raw)))
    }

    fn from_sql_null(_ty: &Type) -> Result<Self, Box<dyn Error + Sync + Send>> {
        Ok(Self(None))
    }

    fn accepts(_ty: &Type) -> bool {
        true
    }
}

/// Run `request` on `client` (which must not be inside a transaction).
pub async fn execute(client: &mut Client, request: &QueryRequest) -> Result<QueryOutput, String> {
    let started = Instant::now();
    let pg = |e: tokio_postgres::Error| format_pg_error(&e, Some(&request.sql));
    if request.types.len() != request.params.len() {
        return Err("internal error: parameter types and values differ in number".into());
    }

    let tx = client
        .build_transaction()
        .read_only(request.read_only)
        .start()
        .await
        .map_err(pg)?;
    // Render timestamptz in the session's zone, like psql.
    let time_zone: String = tx
        .query_one("SELECT current_setting('TimeZone')", &[])
        .await
        .map_err(pg)?
        .get(0);
    let session = decode::Session::with_time_zone(&time_zone);
    let types: Vec<Type> = request.types.iter().copied().map(pg_type).collect();
    let statement = tx.prepare_typed(&request.sql, &types).await.map_err(pg)?;
    if statement.params().len() != request.params.len() {
        return Err(format!(
            "the statement expects {} parameter(s) but {} placeholder(s) were compiled",
            statement.params().len(),
            request.params.len()
        ));
    }
    let columns: Vec<ResultColumn> = statement
        .columns()
        .iter()
        .map(|c| ResultColumn {
            name: c.name().to_owned(),
            type_name: c.type_().name().to_owned(),
            style: decode::column_style(c.type_()),
        })
        .collect();
    let column_types: Vec<Type> = statement
        .columns()
        .iter()
        .map(|c| c.type_().clone())
        .collect();

    let params: Vec<&(dyn ToSql + Sync)> = request
        .params
        .iter()
        .map(|p| p as &(dyn ToSql + Sync))
        .collect();
    let portal = tx.bind(&statement, &params).await.map_err(pg)?;
    // One extra row tells us whether the result was cut off.
    let max_rows = request.max_rows.clamp(1, MAX_ROWS_LIMIT);
    let limit = i32::try_from(max_rows + 1).unwrap_or(i32::MAX);
    // The stream is scoped so it is gone before COMMIT goes out.
    let (rows, truncated, rows_affected) = {
        let stream = tx.query_portal_raw(&portal, limit).await.map_err(pg)?;
        let mut stream = std::pin::pin!(stream);
        let mut rows = Vec::new();
        let mut truncated = false;
        while let Some(row) = stream.next().await {
            let row = row.map_err(pg)?;
            if rows.len() == max_rows {
                truncated = true;
                break;
            }
            let mut cells = Vec::with_capacity(column_types.len());
            for (i, ty) in column_types.iter().enumerate() {
                let raw: RawCell<'_> = row.try_get(i).map_err(pg)?;
                cells.push(decode::decode_in(&session, ty, raw.0));
            }
            rows.push(cells);
        }
        let affected = if truncated {
            None
        } else {
            stream.rows_affected()
        };
        (rows, truncated, affected)
    };
    drop(portal);
    tx.commit().await.map_err(pg)?;

    Ok(QueryOutput {
        columns,
        rows,
        truncated,
        rows_affected,
        elapsed: started.elapsed(),
        read_only: request.read_only,
    })
}

/// Run `sql` (no parameters) on `client` and decode every column like a
/// dashboard result. `session` renders `timestamptz` in the session's zone.
pub async fn query_decoded(
    client: &impl GenericClient,
    sql: &str,
    session: &decode::Session,
) -> Result<QueryOutput, tokio_postgres::Error> {
    let started = Instant::now();
    let statement = client.prepare(sql).await?;
    let columns: Vec<ResultColumn> = statement
        .columns()
        .iter()
        .map(|c| ResultColumn {
            name: c.name().to_owned(),
            type_name: c.type_().name().to_owned(),
            style: decode::column_style(c.type_()),
        })
        .collect();
    let types: Vec<Type> = statement
        .columns()
        .iter()
        .map(|c| c.type_().clone())
        .collect();
    let rows = client.query(&statement, &[]).await?;
    let mut out = Vec::with_capacity(rows.len());
    for row in &rows {
        let mut cells = Vec::with_capacity(types.len());
        for (i, ty) in types.iter().enumerate() {
            let raw: RawCell<'_> = row.try_get(i)?;
            cells.push(decode::decode_in(session, ty, raw.0));
        }
        out.push(cells);
    }
    Ok(QueryOutput {
        columns,
        rows_affected: Some(out.len() as u64),
        rows: out,
        truncated: false,
        elapsed: started.elapsed(),
        read_only: true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::decode::format_value;

    fn roundtrip(canonical: &str) -> String {
        let mut buf = BytesMut::new();
        encode_numeric(canonical, &mut buf).unwrap();
        format_value(&Type::NUMERIC, &buf)
    }

    #[test]
    fn numeric_encoding_round_trips() {
        for v in [
            "0",
            "0.00",
            "1",
            "-1",
            "12.50",
            "1234.5678",
            "10000",
            "100000000.0001",
            "-0.0012",
            "0.00000001",
            "99999999999999999999999999.123456789",
        ] {
            assert_eq!(roundtrip(v), v, "{v}");
        }
    }

    #[test]
    fn numeric_wire_format() {
        let mut buf = BytesMut::new();
        encode_numeric("-1234.56", &mut buf).unwrap();
        // ndigits 2, weight 0, sign 0x4000, dscale 2, digits [1234, 5600]
        assert_eq!(
            &buf[..],
            &[0, 2, 0, 0, 0x40, 0, 0, 2, 0x04, 0xd2, 0x15, 0xe0]
        );
        assert!(encode_numeric("1e5", &mut BytesMut::new()).is_err());
    }

    #[test]
    fn param_type_is_checked() {
        let mut buf = BytesMut::new();
        assert!(ParamValue::Int(1).to_sql(&Type::INT8, &mut buf).is_ok());
        assert!(ParamValue::Int(1).to_sql(&Type::INT4, &mut buf).is_err());
        assert!(matches!(
            ParamValue::Null.to_sql(&Type::UUID, &mut buf),
            Ok(IsNull::Yes)
        ));
    }
}
