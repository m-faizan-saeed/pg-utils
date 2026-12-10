//! PostgreSQL binary result values -> display text.
//!
//! `tokio-postgres` always receives results in binary format. Instead of
//! pulling in a crate per type (chrono, uuid, rust_decimal, ...), the formats
//! are decoded here directly, producing the same text `psql` would show for
//! the common types. Anything unknown or malformed falls back to `\x` hex,
//! so an unexpected OID can never panic or abort a result.
//!
//! `timestamptz` values arrive as UTC instants; they are shown in the
//! session's `TimeZone` (see [`Session`]), like psql does, using jiff's time
//! zone database (pure Rust; the system zoneinfo, bundled on Windows).

use std::fmt::Write as _;
use std::net::{Ipv4Addr, Ipv6Addr};

use jiff::tz::TimeZone;
use tokio_postgres::types::{Kind, Type};

use super::template::PG_EPOCH_DAYS;

/// Session settings that change how values are rendered.
#[derive(Debug, Clone, Default)]
pub struct Session {
    /// Zone for `timestamptz`; `None` = UTC.
    time_zone: Option<TimeZone>,
}

impl Session {
    /// From the session's `TimeZone` setting (an IANA name such as
    /// `Europe/Berlin`, or a POSIX TZ string). Unknown zones fall back to UTC.
    pub fn with_time_zone(name: &str) -> Self {
        let name = name.trim();
        let tz = jiff::tz::db()
            .get(name)
            .or_else(|_| TimeZone::posix(name))
            .ok();
        Self { time_zone: tz }
    }

    /// UTC offset in seconds at `micros` since 2000-01-01 00:00 UTC.
    fn offset_at(&self, micros: i64) -> i64 {
        let Some(tz) = &self.time_zone else {
            return 0;
        };
        // 2000-01-01 is 946_684_800 s after the Unix epoch.
        micros
            .checked_add(946_684_800_000_000)
            .and_then(|unix| jiff::Timestamp::from_microsecond(unix).ok())
            .map_or(0, |ts| i64::from(tz.to_offset(ts).seconds()))
    }
}

/// One decoded cell. `text == None` is SQL `NULL`.
#[derive(Debug, Clone, PartialEq)]
pub struct Cell {
    pub text: Option<String>,
    /// Numeric sort key for number-like columns.
    pub num: Option<f64>,
}

impl Cell {
    pub const NULL: Cell = Cell {
        text: None,
        num: None,
    };
}

/// How a column is presented.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColumnStyle {
    /// Right-aligned, monospace, sorted numerically.
    Number,
    Bool,
    Json,
    /// uuid, dates, times, network addresses, bytea: monospace.
    Mono,
    Text,
}

/// Underlying type of a domain (recursively).
fn base_type(ty: &Type) -> &Type {
    match ty.kind() {
        Kind::Domain(inner) => base_type(inner),
        _ => ty,
    }
}

pub fn column_style(ty: &Type) -> ColumnStyle {
    let ty = base_type(ty);
    match *ty {
        Type::INT2
        | Type::INT4
        | Type::INT8
        | Type::OID
        | Type::FLOAT4
        | Type::FLOAT8
        | Type::NUMERIC
        | Type::MONEY => ColumnStyle::Number,
        Type::BOOL => ColumnStyle::Bool,
        Type::JSON | Type::JSONB => ColumnStyle::Json,
        Type::UUID
        | Type::DATE
        | Type::TIME
        | Type::TIMETZ
        | Type::TIMESTAMP
        | Type::TIMESTAMPTZ
        | Type::INTERVAL
        | Type::INET
        | Type::CIDR
        | Type::MACADDR
        | Type::MACADDR8
        | Type::BYTEA
        | Type::PG_LSN
        | Type::BIT
        | Type::VARBIT => ColumnStyle::Mono,
        _ => match ty.kind() {
            Kind::Array(_) | Kind::Range(_) | Kind::Multirange(_) | Kind::Composite(_) => {
                ColumnStyle::Mono
            }
            _ => ColumnStyle::Text,
        },
    }
}

/// Decode one value (`None` = NULL), rendering times in UTC.
pub fn decode(ty: &Type, raw: Option<&[u8]>) -> Cell {
    decode_in(&Session::default(), ty, raw)
}

/// Decode one value (`None` = NULL) as rendered for `session`.
pub fn decode_in(session: &Session, ty: &Type, raw: Option<&[u8]>) -> Cell {
    let Some(raw) = raw else {
        return Cell::NULL;
    };
    let text = format_value_in(session, ty, raw);
    let num = match column_style(ty) {
        ColumnStyle::Number => text.parse::<f64>().ok().or_else(|| {
            // money: strip everything but the number itself.
            let t: String = text
                .chars()
                .filter(|c| c.is_ascii_digit() || matches!(c, '.' | '-'))
                .collect();
            t.parse().ok()
        }),
        _ => None,
    };
    Cell {
        text: Some(text),
        num,
    }
}

/// Text for a non-NULL value, times in UTC; never fails (hex fallback).
pub fn format_value(ty: &Type, raw: &[u8]) -> String {
    format_value_in(&Session::default(), ty, raw)
}

/// Text for a non-NULL value as rendered for `session`; never fails.
pub fn format_value_in(s: &Session, ty: &Type, raw: &[u8]) -> String {
    try_format(s, ty, raw).unwrap_or_else(|| hex(raw))
}

pub fn hex(raw: &[u8]) -> String {
    let mut s = String::with_capacity(2 + raw.len() * 2);
    s.push_str("\\x");
    for b in raw {
        let _ = write!(s, "{b:02x}");
    }
    s
}

/// Bounds-checked big-endian reader.
struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        if self.0.len() < n {
            return None;
        }
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        Some(a)
    }
    fn u8(&mut self) -> Option<u8> {
        Some(self.take(1)?[0])
    }
    fn i16(&mut self) -> Option<i16> {
        Some(i16::from_be_bytes(self.take(2)?.try_into().ok()?))
    }
    fn u16(&mut self) -> Option<u16> {
        Some(u16::from_be_bytes(self.take(2)?.try_into().ok()?))
    }
    fn i32(&mut self) -> Option<i32> {
        Some(i32::from_be_bytes(self.take(4)?.try_into().ok()?))
    }
    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_be_bytes(self.take(4)?.try_into().ok()?))
    }
    fn i64(&mut self) -> Option<i64> {
        Some(i64::from_be_bytes(self.take(8)?.try_into().ok()?))
    }
    fn f32(&mut self) -> Option<f32> {
        Some(f32::from_be_bytes(self.take(4)?.try_into().ok()?))
    }
    fn f64(&mut self) -> Option<f64> {
        Some(f64::from_be_bytes(self.take(8)?.try_into().ok()?))
    }
    /// Length-prefixed (`i32`, -1 = NULL) value.
    fn value(&mut self) -> Option<Option<&'a [u8]>> {
        let len = self.i32()?;
        if len < 0 {
            return Some(None);
        }
        Some(Some(self.take(len as usize)?))
    }
    fn done(&self) -> bool {
        self.0.is_empty()
    }
}

/// `Some` only when the whole buffer was consumed as expected.
fn exact<T>(r: &Reader<'_>, v: T) -> Option<T> {
    r.done().then_some(v)
}

fn utf8(raw: &[u8]) -> String {
    String::from_utf8_lossy(raw).into_owned()
}

fn try_format(s: &Session, ty: &Type, raw: &[u8]) -> Option<String> {
    let mut r = Reader(raw);
    match ty.kind() {
        Kind::Domain(inner) => return try_format(s, inner, raw),
        Kind::Enum(_) => return Some(utf8(raw)),
        Kind::Array(elem) => return format_array(s, elem, raw),
        Kind::Range(sub) => return format_range(s, sub, raw),
        Kind::Multirange(_) => return format_multirange(s, ty, raw),
        Kind::Composite(fields) => {
            let types: Vec<Type> = fields.iter().map(|f| f.type_().clone()).collect();
            return format_record(s, Some(&types), raw);
        }
        _ => {}
    }
    Some(match *ty {
        Type::BOOL => {
            let v = r.u8()?;
            exact(&r, if v != 0 { "true" } else { "false" }.to_owned())?
        }
        Type::INT2 => {
            let v = r.i16()?;
            exact(&r, v.to_string())?
        }
        Type::INT4 => {
            let v = r.i32()?;
            exact(&r, v.to_string())?
        }
        Type::INT8 => {
            let v = r.i64()?;
            exact(&r, v.to_string())?
        }
        Type::OID
        | Type::XID
        | Type::CID
        | Type::REGPROC
        | Type::REGPROCEDURE
        | Type::REGOPER
        | Type::REGOPERATOR
        | Type::REGCLASS
        | Type::REGTYPE
        | Type::REGCONFIG
        | Type::REGDICTIONARY
        | Type::REGNAMESPACE
        | Type::REGROLE
        | Type::REGCOLLATION => {
            let v = r.u32()?;
            exact(&r, v.to_string())?
        }
        Type::XID8 => {
            let v = r.i64()? as u64;
            exact(&r, v.to_string())?
        }
        Type::FLOAT4 => {
            let v = r.f32()?;
            exact(&r, float(f64::from(v), v.to_string()))?
        }
        Type::FLOAT8 => {
            let v = r.f64()?;
            exact(&r, float(v, v.to_string()))?
        }
        Type::NUMERIC => format_numeric(raw)?,
        Type::MONEY => {
            let v = r.i64()?;
            let sign = if v < 0 { "-" } else { "" };
            let a = v.unsigned_abs();
            exact(&r, format!("{sign}{}.{:02}", a / 100, a % 100))?
        }
        Type::TEXT
        | Type::VARCHAR
        | Type::BPCHAR
        | Type::NAME
        | Type::UNKNOWN
        | Type::XML
        | Type::JSON
        | Type::REFCURSOR => utf8(raw),
        Type::JSONB | Type::JSONPATH => {
            // Version byte (1) followed by text.
            let version = r.u8()?;
            if version != 1 {
                return None;
            }
            utf8(r.0)
        }
        Type::CHAR => {
            let b = r.u8()?;
            exact(&r, ())?;
            if b.is_ascii() {
                char::from(b).to_string()
            } else {
                format!("\\{b:03o}")
            }
        }
        Type::BYTEA => hex(raw),
        Type::UUID => {
            if raw.len() != 16 {
                return None;
            }
            let h: String = raw.iter().map(|b| format!("{b:02x}")).collect();
            format!(
                "{}-{}-{}-{}-{}",
                &h[0..8],
                &h[8..12],
                &h[12..16],
                &h[16..20],
                &h[20..32]
            )
        }
        Type::DATE => {
            let v = r.i32()?;
            exact(&r, format_date(v))?
        }
        Type::TIMESTAMP => {
            let v = r.i64()?;
            exact(&r, format_timestamp(v, false))?
        }
        Type::TIMESTAMPTZ => {
            let v = r.i64()?;
            exact(&r, format_timestamptz(v, s.offset_at(v)))?
        }
        Type::TIME => {
            let v = r.i64()?;
            exact(&r, format_time(v))?
        }
        Type::TIMETZ => {
            let t = r.i64()?;
            // Seconds *west* of UTC.
            let zone = r.i32()?;
            exact(
                &r,
                format!("{}{}", format_time(t), format_offset(-i64::from(zone))),
            )?
        }
        Type::INTERVAL => {
            let micros = r.i64()?;
            let days = r.i32()?;
            let months = r.i32()?;
            exact(&r, format_interval(months, days, micros))?
        }
        Type::INET | Type::CIDR => format_inet(raw)?,
        Type::MACADDR | Type::MACADDR8 => {
            if raw.len() != 6 && raw.len() != 8 {
                return None;
            }
            raw.iter()
                .map(|b| format!("{b:02x}"))
                .collect::<Vec<_>>()
                .join(":")
        }
        Type::BIT | Type::VARBIT => {
            let bits = r.i32()?;
            if bits < 0 || r.0.len() != (bits as usize).div_ceil(8) {
                return None;
            }
            (0..bits as usize)
                .map(|i| {
                    if r.0[i / 8] & (0x80 >> (i % 8)) != 0 {
                        '1'
                    } else {
                        '0'
                    }
                })
                .collect()
        }
        Type::PG_LSN => {
            let v = r.i64()? as u64;
            exact(&r, format!("{:X}/{:X}", v >> 32, v & 0xffff_ffff))?
        }
        Type::TID => {
            let block = r.u32()?;
            let offset = r.u16()?;
            exact(&r, format!("({block},{offset})"))?
        }
        Type::POINT => {
            let x = r.f64()?;
            let y = r.f64()?;
            exact(
                &r,
                format!("({},{})", float(x, x.to_string()), float(y, y.to_string())),
            )?
        }
        Type::RECORD => format_record(s, None, raw)?,
        _ => match ty.name() {
            "citext" => utf8(raw),
            // Extension types whose binary form is a version byte + text.
            "ltree" | "lquery" | "ltxtquery" => {
                if r.u8()? != 1 {
                    return None;
                }
                utf8(r.0)
            }
            _ => return None,
        },
    })
}

fn float(v: f64, shortest: String) -> String {
    if v.is_nan() {
        "NaN".into()
    } else if v.is_infinite() {
        if v > 0.0 { "Infinity" } else { "-Infinity" }.into()
    } else {
        shortest
    }
}

fn format_numeric(raw: &[u8]) -> Option<String> {
    let mut r = Reader(raw);
    let ndigits = r.i16()?;
    let weight = r.i16()?;
    let sign = r.u16()?;
    let dscale = r.u16()?;
    if ndigits < 0 {
        return None;
    }
    let digits: Vec<i16> = (0..ndigits).map(|_| r.i16()).collect::<Option<_>>()?;
    exact(&r, ())?;
    match sign {
        0xC000 => return Some("NaN".into()),
        0xD000 => return Some("Infinity".into()),
        0xF000 => return Some("-Infinity".into()),
        0x0000 | 0x4000 => {}
        _ => return None,
    }
    if digits.iter().any(|d| !(0..10_000).contains(d)) {
        return None;
    }
    let digit = |g: i32| -> i16 {
        if g >= 0 && (g as usize) < digits.len() {
            digits[g as usize]
        } else {
            0
        }
    };
    let mut s = String::new();
    if sign == 0x4000 {
        s.push('-');
    }
    let weight = i32::from(weight);
    if weight < 0 {
        s.push('0');
    } else {
        for g in 0..=weight {
            if g == 0 {
                let _ = write!(s, "{}", digit(g));
            } else {
                let _ = write!(s, "{:04}", digit(g));
            }
        }
    }
    let dscale = usize::from(dscale);
    if dscale > 0 {
        let mut frac = String::with_capacity(dscale + 4);
        let mut g = weight + 1;
        while frac.len() < dscale {
            let _ = write!(frac, "{:04}", digit(g));
            g += 1;
        }
        frac.truncate(dscale);
        s.push('.');
        s.push_str(&frac);
    }
    Some(s)
}

/// (year, month, day) from days since 1970-01-01.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn format_ymd(days_since_pg_epoch: i64) -> (String, bool) {
    let (y, m, d) = civil_from_days(days_since_pg_epoch + PG_EPOCH_DAYS);
    // Year 0 is 1 BC in PostgreSQL's output.
    if y <= 0 {
        (format!("{:04}-{m:02}-{d:02}", 1 - y), true)
    } else {
        (format!("{y:04}-{m:02}-{d:02}"), false)
    }
}

pub fn format_date(days: i32) -> String {
    match days {
        i32::MAX => "infinity".into(),
        i32::MIN => "-infinity".into(),
        d => {
            let (s, bc) = format_ymd(i64::from(d));
            if bc { format!("{s} BC") } else { s }
        }
    }
}

const DAY_MICROS: i64 = 86_400_000_000;

/// `timestamp` (no zone).
pub fn format_timestamp(micros: i64, tz: bool) -> String {
    if tz {
        format_timestamptz(micros, 0)
    } else {
        format_timestamp_with(micros, None)
    }
}

/// `timestamptz` shown at `offset` seconds east of UTC, like
/// `2024-02-29 18:35:07.25+05:30`.
pub fn format_timestamptz(utc_micros: i64, offset: i64) -> String {
    format_timestamp_with(utc_micros, Some(offset))
}

fn format_timestamp_with(micros: i64, offset: Option<i64>) -> String {
    match micros {
        i64::MAX => return "infinity".into(),
        i64::MIN => return "-infinity".into(),
        _ => {}
    }
    let local = micros.saturating_add(offset.unwrap_or(0).saturating_mul(1_000_000));
    let days = local.div_euclid(DAY_MICROS);
    let time = local.rem_euclid(DAY_MICROS);
    let (date, bc) = format_ymd(days);
    let mut s = format!("{date} {}", format_time(time));
    if let Some(offset) = offset {
        s.push_str(&format_offset(offset));
    }
    if bc {
        s.push_str(" BC");
    }
    s
}

/// `HH:MM:SS[.ffffff]` (trailing zeros of the fraction trimmed).
fn format_time(micros: i64) -> String {
    let secs = micros / 1_000_000;
    let frac = micros % 1_000_000;
    let mut s = format!("{:02}:{:02}:{:02}", secs / 3600, secs / 60 % 60, secs % 60);
    if frac != 0 {
        let f = format!("{frac:06}");
        s.push('.');
        s.push_str(f.trim_end_matches('0'));
    }
    s
}

/// `+HH[:MM[:SS]]` for an offset in seconds east of UTC.
fn format_offset(east: i64) -> String {
    let sign = if east < 0 { '-' } else { '+' };
    let a = east.abs();
    let mut s = format!("{sign}{:02}", a / 3600);
    if a % 3600 != 0 {
        let _ = write!(s, ":{:02}", a / 60 % 60);
        if a % 60 != 0 {
            let _ = write!(s, ":{:02}", a % 60);
        }
    }
    s
}

/// PostgreSQL's default `IntervalStyle = postgres` output.
pub fn format_interval(months: i32, days: i32, micros: i64) -> String {
    let mut parts = Vec::new();
    let plural = |n: i64, unit: &str| {
        if n == 1 {
            format!("{n} {unit}")
        } else {
            format!("{n} {unit}s")
        }
    };
    let (years, mons) = (months / 12, months % 12);
    if years != 0 {
        parts.push(plural(i64::from(years), "year"));
    }
    if mons != 0 {
        parts.push(plural(i64::from(mons), "mon"));
    }
    if days != 0 {
        parts.push(plural(i64::from(days), "day"));
    }
    if micros != 0 || parts.is_empty() {
        let sign = if micros < 0 { "-" } else { "" };
        // `unsigned_abs` avoids overflow at i64::MIN.
        let a = micros.unsigned_abs();
        let secs = a / 1_000_000;
        let frac = a % 1_000_000;
        let mut t = format!(
            "{sign}{:02}:{:02}:{:02}",
            secs / 3600,
            secs / 60 % 60,
            secs % 60
        );
        if frac != 0 {
            let f = format!("{frac:06}");
            t.push('.');
            t.push_str(f.trim_end_matches('0'));
        }
        parts.push(t);
    }
    parts.join(" ")
}

fn format_inet(raw: &[u8]) -> Option<String> {
    let mut r = Reader(raw);
    let family = r.u8()?;
    let bits = r.u8()?;
    let is_cidr = r.u8()? != 0;
    let len = usize::from(r.u8()?);
    let addr = r.take(len)?;
    exact(&r, ())?;
    let (text, max) = match (family, len) {
        (2, 4) => (
            Ipv4Addr::new(addr[0], addr[1], addr[2], addr[3]).to_string(),
            32,
        ),
        (3, 16) => {
            let a: [u8; 16] = addr.try_into().ok()?;
            (Ipv6Addr::from(a).to_string(), 128)
        }
        _ => return None,
    };
    Some(if is_cidr || bits != max {
        format!("{text}/{bits}")
    } else {
        text
    })
}

/// Quote an element the way `array_out` does.
fn quote_array_elem(s: &str) -> String {
    let needs = s.is_empty()
        || s.eq_ignore_ascii_case("NULL")
        || s.chars()
            .any(|c| matches!(c, '{' | '}' | ',' | '"' | '\\') || c.is_whitespace());
    if !needs {
        return s.to_owned();
    }
    let mut q = String::with_capacity(s.len() + 2);
    q.push('"');
    for c in s.chars() {
        if matches!(c, '"' | '\\') {
            q.push('\\');
        }
        q.push(c);
    }
    q.push('"');
    q
}

/// Quote a field the way `record_out` / `range_out` do.
fn quote_record_field(s: &str, extra: &[char]) -> String {
    let needs = s.is_empty()
        || s.chars().any(|c| {
            matches!(c, '(' | ')' | ',' | '"' | '\\') || extra.contains(&c) || c.is_whitespace()
        });
    if !needs {
        return s.to_owned();
    }
    let mut q = String::with_capacity(s.len() + 2);
    q.push('"');
    for c in s.chars() {
        if matches!(c, '"' | '\\') {
            q.push(c);
        }
        q.push(c);
    }
    q.push('"');
    q
}

fn format_array(s: &Session, elem: &Type, raw: &[u8]) -> Option<String> {
    let mut r = Reader(raw);
    let ndim = r.i32()?;
    let _has_nulls = r.i32()?;
    let _elem_oid = r.u32()?;
    if !(0..=6).contains(&ndim) {
        return None;
    }
    let mut dims = Vec::with_capacity(ndim as usize);
    let mut lower_bounds = Vec::with_capacity(ndim as usize);
    for _ in 0..ndim {
        let len = r.i32()?;
        let lb = r.i32()?;
        if len < 0 {
            return None;
        }
        dims.push(len as usize);
        lower_bounds.push(lb);
    }
    if ndim == 0 {
        return exact(&r, "{}".to_owned());
    }
    let total: usize = dims.iter().try_fold(1usize, |acc, &d| acc.checked_mul(d))?;
    let mut items = Vec::with_capacity(total.min(1 << 16));
    for _ in 0..total {
        items.push(match r.value()? {
            None => "NULL".to_owned(),
            Some(v) => quote_array_elem(&format_value_in(s, elem, v)),
        });
    }
    exact(&r, ())?;

    fn nest(dims: &[usize], items: &[String], out: &mut String) {
        out.push('{');
        if dims.len() == 1 {
            out.push_str(&items.join(","));
        } else {
            let chunk = items.len() / dims[0].max(1);
            for (i, part) in items.chunks(chunk.max(1)).enumerate() {
                if i > 0 {
                    out.push(',');
                }
                nest(&dims[1..], part, out);
            }
        }
        out.push('}');
    }
    let mut out = String::new();
    // Non-default lower bounds are part of the text form: [0:2]={...}.
    if lower_bounds.iter().any(|&lb| lb != 1) {
        for (lb, len) in lower_bounds.iter().zip(&dims) {
            let _ = write!(out, "[{lb}:{}]", i64::from(*lb) + *len as i64 - 1);
        }
        out.push('=');
    }
    nest(&dims, &items, &mut out);
    Some(out)
}

fn format_range(s: &Session, sub: &Type, raw: &[u8]) -> Option<String> {
    let mut r = Reader(raw);
    let flags = r.u8()?;
    if flags & 0x01 != 0 {
        return exact(&r, "empty".to_owned());
    }
    let bound = |r: &mut Reader<'_>, infinite: bool| -> Option<String> {
        if infinite {
            return Some(String::new());
        }
        let v = r.value()??;
        Some(quote_record_field(&format_value_in(s, sub, v), &['[', ']']))
    };
    let lower = bound(&mut r, flags & 0x08 != 0)?;
    let upper = bound(&mut r, flags & 0x10 != 0)?;
    exact(&r, ())?;
    Some(format!(
        "{}{lower},{upper}{}",
        if flags & 0x02 != 0 { '[' } else { '(' },
        if flags & 0x04 != 0 { ']' } else { ')' }
    ))
}

fn format_multirange(s: &Session, ty: &Type, raw: &[u8]) -> Option<String> {
    // Each element is a range value; accept either the range type or its
    // subtype as the multirange's element type.
    let Kind::Multirange(range_sub) = ty.kind() else {
        return None;
    };
    let mut r = Reader(raw);
    let count = r.i32()?;
    let mut parts = Vec::new();
    for _ in 0..count.max(0) {
        let v = r.value()??;
        let sub = match range_sub.kind() {
            Kind::Range(s) => s,
            _ => range_sub,
        };
        parts.push(format_range(s, sub, v)?);
    }
    exact(&r, ())?;
    Some(format!("{{{}}}", parts.join(",")))
}

fn format_record(s: &Session, types: Option<&[Type]>, raw: &[u8]) -> Option<String> {
    let mut r = Reader(raw);
    let count = r.i32()?;
    if count < 0 {
        return None;
    }
    let mut fields = Vec::with_capacity(count as usize);
    for i in 0..count as usize {
        let oid = r.u32()?;
        let ty = types
            .and_then(|t| t.get(i).cloned())
            .or_else(|| Type::from_oid(oid));
        fields.push(match r.value()? {
            None => String::new(),
            Some(v) => {
                let text = match &ty {
                    Some(t) => format_value_in(s, t, v),
                    None => hex(v),
                };
                quote_record_field(&text, &[])
            }
        });
    }
    exact(&r, ())?;
    Some(format!("({})", fields.join(",")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::template::days_from_civil;

    fn be(parts: &[&[u8]]) -> Vec<u8> {
        parts.concat()
    }

    #[test]
    fn scalars() {
        assert_eq!(format_value(&Type::BOOL, &[1]), "true");
        assert_eq!(format_value(&Type::INT4, &(-42i32).to_be_bytes()), "-42");
        assert_eq!(format_value(&Type::FLOAT8, &0.1f64.to_be_bytes()), "0.1");
        assert_eq!(
            format_value(&Type::FLOAT8, &f64::INFINITY.to_be_bytes()),
            "Infinity"
        );
        assert_eq!(format_value(&Type::TEXT, "héllo".as_bytes()), "héllo");
        assert_eq!(format_value(&Type::JSONB, b"\x01{\"a\": 1}"), "{\"a\": 1}");
        assert_eq!(format_value(&Type::BYTEA, &[0xde, 0xad]), "\\xdead");
        assert_eq!(
            format_value(&Type::MONEY, &(-1234i64).to_be_bytes()),
            "-12.34"
        );
        let uuid = [
            0xa0, 0xee, 0xbc, 0x99, 0x9c, 0x0b, 0x4e, 0xf8, 0xbb, 0x6d, 0x6b, 0xb9, 0xbd, 0x38,
            0x0a, 0x11,
        ];
        assert_eq!(
            format_value(&Type::UUID, &uuid),
            "a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11"
        );
    }

    #[test]
    fn malformed_values_fall_back_to_hex() {
        assert_eq!(format_value(&Type::INT4, &[1, 2]), "\\x0102");
        assert_eq!(format_value(&Type::UUID, &[1]), "\\x01");
        // An array claiming more elements than it has.
        let arr = be(&[
            &1i32.to_be_bytes(),
            &0i32.to_be_bytes(),
            &23u32.to_be_bytes(),
            &5i32.to_be_bytes(),
            &1i32.to_be_bytes(),
        ]);
        assert!(format_value(&Type::INT4_ARRAY, &arr).starts_with("\\x"));
    }

    #[test]
    fn numerics() {
        // 1234.5600 -> digits [1234, 5600], weight 0, dscale 4
        let n = be(&[
            &2i16.to_be_bytes(),
            &0i16.to_be_bytes(),
            &0u16.to_be_bytes(),
            &4u16.to_be_bytes(),
            &1234i16.to_be_bytes(),
            &5600i16.to_be_bytes(),
        ]);
        assert_eq!(format_numeric(&n).unwrap(), "1234.5600");
        // -0.0012 -> digits [12], weight -1, dscale 4
        let n = be(&[
            &1i16.to_be_bytes(),
            &(-1i16).to_be_bytes(),
            &0x4000u16.to_be_bytes(),
            &4u16.to_be_bytes(),
            &12i16.to_be_bytes(),
        ]);
        assert_eq!(format_numeric(&n).unwrap(), "-0.0012");
        // 10000000 -> digits [1000], weight 1 (i.e. 1000 * 10000^1)
        let n = be(&[
            &1i16.to_be_bytes(),
            &1i16.to_be_bytes(),
            &0u16.to_be_bytes(),
            &0u16.to_be_bytes(),
            &1000i16.to_be_bytes(),
        ]);
        assert_eq!(format_numeric(&n).unwrap(), "10000000");
        let zero = be(&[
            &0i16.to_be_bytes(),
            &0i16.to_be_bytes(),
            &0u16.to_be_bytes(),
            &2u16.to_be_bytes(),
        ]);
        assert_eq!(format_numeric(&zero).unwrap(), "0.00");
        let nan = be(&[
            &0i16.to_be_bytes(),
            &0i16.to_be_bytes(),
            &0xC000u16.to_be_bytes(),
            &0u16.to_be_bytes(),
        ]);
        assert_eq!(format_numeric(&nan).unwrap(), "NaN");
    }

    #[test]
    fn dates_and_times() {
        assert_eq!(format_date(0), "2000-01-01");
        assert_eq!(format_date(-1), "1999-12-31");
        assert_eq!(format_date(8825), "2024-02-29");
        assert_eq!(format_date(i32::MAX), "infinity");
        let bc = (days_from_civil(0, 12, 31) - PG_EPOCH_DAYS) as i32;
        assert_eq!(format_date(bc), "0001-12-31 BC");
        let ts = (8825 * DAY_MICROS) + 13 * 3_600_000_000 + 5 * 60_000_000 + 7_250_000;
        assert_eq!(format_timestamp(ts, false), "2024-02-29 13:05:07.25");
        assert_eq!(format_timestamp(ts, true), "2024-02-29 13:05:07.25+00");
        assert_eq!(
            format_timestamptz(ts, 19_800),
            "2024-02-29 18:35:07.25+05:30"
        );
        assert_eq!(
            format_timestamptz(ts, -5 * 3600),
            "2024-02-29 08:05:07.25-05"
        );
        assert_eq!(format_timestamp(-1, false), "1999-12-31 23:59:59.999999");
        let ttz = be(&[
            &(3_600_000_000i64).to_be_bytes(),
            &(-19_800i32).to_be_bytes(),
        ]);
        assert_eq!(format_value(&Type::TIMETZ, &ttz), "01:00:00+05:30");
        assert_eq!(
            format_interval(14, 3, 3_723_500_000),
            "1 year 2 mons 3 days 01:02:03.5"
        );
        assert_eq!(format_interval(0, -1, 0), "-1 days");
        assert_eq!(format_interval(0, 0, 0), "00:00:00");
        assert_eq!(format_interval(0, 0, -60_000_000), "-00:01:00");
        assert_eq!(days_from_civil(2000, 1, 1), PG_EPOCH_DAYS);
    }

    #[test]
    fn session_time_zone_applies_to_timestamptz() {
        // 2024-07-01 12:00 UTC and 2024-01-01 12:00 UTC (DST vs. standard).
        let summer =
            (days_from_civil(2024, 7, 1) - PG_EPOCH_DAYS) * DAY_MICROS + 12 * 3_600_000_000;
        let winter =
            (days_from_civil(2024, 1, 1) - PG_EPOCH_DAYS) * DAY_MICROS + 12 * 3_600_000_000;
        let berlin = Session::with_time_zone("Europe/Berlin");
        let s =
            |v: i64, sess: &Session| format_value_in(sess, &Type::TIMESTAMPTZ, &v.to_be_bytes());
        assert_eq!(s(summer, &berlin), "2024-07-01 14:00:00+02");
        assert_eq!(s(winter, &berlin), "2024-01-01 13:00:00+01");
        assert_eq!(s(summer, &Session::default()), "2024-07-01 12:00:00+00");
        // Unknown zones fall back to UTC rather than failing.
        assert_eq!(
            s(summer, &Session::with_time_zone("Not/AZone")),
            "2024-07-01 12:00:00+00"
        );
        // POSIX TZ strings work too.
        assert_eq!(
            s(winter, &Session::with_time_zone("<+0530>-5:30")),
            "2024-01-01 17:30:00+05:30"
        );
    }

    #[test]
    fn network() {
        assert_eq!(
            format_inet(&[2, 32, 0, 4, 192, 168, 0, 1]).unwrap(),
            "192.168.0.1"
        );
        assert_eq!(
            format_inet(&[2, 24, 1, 4, 10, 0, 0, 0]).unwrap(),
            "10.0.0.0/24"
        );
        let mut v6 = vec![3, 128, 0, 16];
        v6.extend_from_slice(&Ipv6Addr::LOCALHOST.octets());
        assert_eq!(format_inet(&v6).unwrap(), "::1");
    }

    #[test]
    fn arrays_ranges_records() {
        // text[] {a,"b c",NULL}
        let mut a = be(&[
            &1i32.to_be_bytes(),
            &1i32.to_be_bytes(),
            &25u32.to_be_bytes(),
            &3i32.to_be_bytes(),
            &1i32.to_be_bytes(),
        ]);
        for v in [Some(&b"a"[..]), Some(b"b c"), None] {
            match v {
                Some(v) => {
                    a.extend_from_slice(&(v.len() as i32).to_be_bytes());
                    a.extend_from_slice(v);
                }
                None => a.extend_from_slice(&(-1i32).to_be_bytes()),
            }
        }
        assert_eq!(format_value(&Type::TEXT_ARRAY, &a), "{a,\"b c\",NULL}");

        // int4[][] {{1,2},{3,4}}
        let mut m = be(&[
            &2i32.to_be_bytes(),
            &0i32.to_be_bytes(),
            &23u32.to_be_bytes(),
            &2i32.to_be_bytes(),
            &1i32.to_be_bytes(),
            &2i32.to_be_bytes(),
            &1i32.to_be_bytes(),
        ]);
        for v in 1..=4i32 {
            m.extend_from_slice(&4i32.to_be_bytes());
            m.extend_from_slice(&v.to_be_bytes());
        }
        assert_eq!(format_value(&Type::INT4_ARRAY, &m), "{{1,2},{3,4}}");

        // int4range [1,10)
        let r = be(&[
            &[0x02],
            &4i32.to_be_bytes(),
            &1i32.to_be_bytes(),
            &4i32.to_be_bytes(),
            &10i32.to_be_bytes(),
        ]);
        assert_eq!(format_value(&Type::INT4_RANGE, &r), "[1,10)");
        assert_eq!(format_value(&Type::INT4_RANGE, &[0x01]), "empty");
        // (,5] : lower infinite
        let r = be(&[&[0x08 | 0x04], &4i32.to_be_bytes(), &5i32.to_be_bytes()]);
        assert_eq!(format_value(&Type::INT4_RANGE, &r), "(,5]");

        // record (1,"a b",)
        let rec = be(&[
            &3i32.to_be_bytes(),
            &23u32.to_be_bytes(),
            &4i32.to_be_bytes(),
            &1i32.to_be_bytes(),
            &25u32.to_be_bytes(),
            &3i32.to_be_bytes(),
            b"a b",
            &25u32.to_be_bytes(),
            &(-1i32).to_be_bytes(),
        ]);
        assert_eq!(format_value(&Type::RECORD, &rec), "(1,\"a b\",)");
    }

    #[test]
    fn cells_carry_sort_keys() {
        let c = decode(&Type::NUMERIC, None);
        assert_eq!(c, Cell::NULL);
        let c = decode(&Type::INT8, Some(&7i64.to_be_bytes()));
        assert_eq!(c.num, Some(7.0));
        let c = decode(&Type::TEXT, Some(b"7"));
        assert_eq!(c.num, None);
        assert_eq!(column_style(&Type::INT8), ColumnStyle::Number);
        assert_eq!(column_style(&Type::TEXT_ARRAY), ColumnStyle::Mono);
        assert_eq!(column_style(&Type::JSONB), ColumnStyle::Json);
    }
}
