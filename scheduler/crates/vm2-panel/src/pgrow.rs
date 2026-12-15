//! PostgreSQL rows as the JSON objects node-postgres hands Node's repositories, with vm2api's
//! custom type parsers (`src/lib/db/pg/pg-pool.mjs:19-48`): INT8 / NUMERIC → JS number
//! (`Number(text)`), DATE → its text, TIMESTAMP(TZ) → `new Date(...).toISOString()`, JSON → parsed.

use bytes::Buf;
use serde_json::{Map, Value};
use tokio_postgres::Row;
use tokio_postgres::types::{FromSql, Type};
use vm2_store::jscompat_local::{iso_from_ms, number_value, string_to_number};

/// NUMERIC decoded to its exact decimal text (PostgreSQL binary format).
struct NumericText(String);

impl<'a> FromSql<'a> for NumericText {
    fn from_sql(
        _ty: &Type,
        mut raw: &'a [u8],
    ) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        if raw.len() < 8 {
            return Err("short numeric".into());
        }
        let ndigits = raw.get_i16() as i64;
        let weight = raw.get_i16() as i64;
        let sign = raw.get_u16();
        let _dscale = raw.get_u16();
        match sign {
            0xC000 => return Ok(NumericText("NaN".into())),
            0xD000 => return Ok(NumericText("Infinity".into())),
            0xF000 => return Ok(NumericText("-Infinity".into())),
            _ => {}
        }
        let mut digits = Vec::with_capacity(ndigits.max(0) as usize);
        for _ in 0..ndigits.max(0) {
            if raw.len() < 2 {
                return Err("short numeric digits".into());
            }
            digits.push(raw.get_i16() as i64);
        }
        let digit = |i: i64| -> i64 {
            if i >= 0 && (i as usize) < digits.len() {
                digits[i as usize]
            } else {
                0
            }
        };
        let mut int_part = String::new();
        if weight < 0 {
            int_part.push('0');
        } else {
            for i in 0..=weight {
                if i == 0 {
                    int_part.push_str(&digit(i).to_string());
                } else {
                    int_part.push_str(&format!("{:04}", digit(i)));
                }
            }
        }
        let mut frac = String::new();
        let first_frac = weight + 1;
        for i in first_frac..ndigits.max(first_frac) {
            frac.push_str(&format!("{:04}", digit(i)));
        }
        if weight < -1 {
            frac = "0000".repeat((-1 - weight) as usize) + &frac;
        }
        let mut s = String::new();
        if sign == 0x4000 {
            s.push('-');
        }
        s.push_str(&int_part);
        if !frac.is_empty() {
            s.push('.');
            s.push_str(&frac);
        }
        Ok(NumericText(s))
    }

    fn accepts(ty: &Type) -> bool {
        *ty == Type::NUMERIC
    }
}

/// TIMESTAMP / TIMESTAMPTZ as microseconds since 2000-01-01.
struct PgMicros(i64);

impl<'a> FromSql<'a> for PgMicros {
    fn from_sql(
        _ty: &Type,
        mut raw: &'a [u8],
    ) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        if raw.len() < 8 {
            return Err("short timestamp".into());
        }
        Ok(PgMicros(raw.get_i64()))
    }
    fn accepts(ty: &Type) -> bool {
        *ty == Type::TIMESTAMPTZ || *ty == Type::TIMESTAMP
    }
}

/// DATE as days since 2000-01-01.
struct PgDays(i32);

impl<'a> FromSql<'a> for PgDays {
    fn from_sql(
        _ty: &Type,
        mut raw: &'a [u8],
    ) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        if raw.len() < 4 {
            return Err("short date".into());
        }
        Ok(PgDays(raw.get_i32()))
    }
    fn accepts(ty: &Type) -> bool {
        *ty == Type::DATE
    }
}

const PG_EPOCH_MS: i64 = 946_684_800_000;

/// `YYYY-MM-DD` of days since 2000-01-01.
fn date_text(days: i32) -> String {
    let iso = iso_from_ms(PG_EPOCH_MS + days as i64 * 86_400_000);
    iso.get(..10).unwrap_or(&iso).to_owned()
}

/// One column as node-postgres (with the vm2api parsers) would give it.
pub fn col_json(row: &Row, i: usize) -> Value {
    let t = row.columns()[i].type_();
    let v: Option<Value> = if *t == Type::INT4 {
        row.try_get::<_, Option<i32>>(i)
            .ok()
            .flatten()
            .map(Value::from)
    } else if *t == Type::INT8 {
        row.try_get::<_, Option<i64>>(i)
            .ok()
            .flatten()
            .map(|n| number_value(n as f64))
    } else if *t == Type::INT2 {
        row.try_get::<_, Option<i16>>(i)
            .ok()
            .flatten()
            .map(Value::from)
    } else if *t == Type::FLOAT8 {
        row.try_get::<_, Option<f64>>(i)
            .ok()
            .flatten()
            .map(number_value)
    } else if *t == Type::FLOAT4 {
        row.try_get::<_, Option<f32>>(i)
            .ok()
            .flatten()
            .map(|f| number_value(f as f64))
    } else if *t == Type::NUMERIC {
        row.try_get::<_, Option<NumericText>>(i)
            .ok()
            .flatten()
            .map(|n| number_value(string_to_number(&n.0)))
    } else if *t == Type::BOOL {
        row.try_get::<_, Option<bool>>(i)
            .ok()
            .flatten()
            .map(Value::Bool)
    } else if *t == Type::TIMESTAMPTZ || *t == Type::TIMESTAMP {
        row.try_get::<_, Option<PgMicros>>(i)
            .ok()
            .flatten()
            .map(|m| Value::String(iso_from_ms(PG_EPOCH_MS + m.0.div_euclid(1000))))
    } else if *t == Type::DATE {
        row.try_get::<_, Option<PgDays>>(i)
            .ok()
            .flatten()
            .map(|d| Value::String(date_text(d.0)))
    } else if *t == Type::JSON || *t == Type::JSONB {
        row.try_get::<_, Option<Value>>(i).ok().flatten()
    } else if *t == Type::TEXT_ARRAY {
        row.try_get::<_, Option<Vec<Option<String>>>>(i)
            .ok()
            .flatten()
            .map(|v| {
                Value::Array(
                    v.into_iter()
                        .map(|s| s.map(Value::String).unwrap_or(Value::Null))
                        .collect(),
                )
            })
    } else {
        row.try_get::<_, Option<String>>(i)
            .ok()
            .flatten()
            .map(Value::String)
    };
    v.unwrap_or(Value::Null)
}

/// The whole row (`res.rows[i]`).
pub fn row_json(row: &Row) -> Value {
    let mut m = Map::new();
    for (i, col) in row.columns().iter().enumerate() {
        m.insert(col.name().to_owned(), col_json(row, i));
    }
    Value::Object(m)
}

pub fn rows_json(rows: &[Row]) -> Vec<Value> {
    rows.iter().map(row_json).collect()
}
