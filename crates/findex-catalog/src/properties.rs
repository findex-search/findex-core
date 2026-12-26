//! Volume Properties: the free-form typed key-value set an Agent reports per Volume.
//!
//! Stored one row per key in `volume_properties`, the value in SQLite's own type (INTEGER, REAL,
//! TEXT) with a `type` column that keeps `int`/`flag`/`time` apart (all INTEGER in SQLite). One
//! row per key, not a blob: the set can be read and filtered with plain SQL (`WHERE key LIKE
//! 'smart.%'`), and each announce replaces it in the same transaction as the Volume row.

use std::collections::BTreeMap;

use findex_proto::v1::PropertyValue;
use findex_proto::v1::property_value::Kind;
use rusqlite::{Connection, params};

use crate::{Catalog, CatalogError, DeviceId};

/// A Volume's properties, in key order.
pub type Properties = BTreeMap<String, PropertyValue>;

/// Replaces every property of one Volume with `props`.
pub(crate) fn replace(
    conn: &Connection,
    device: DeviceId,
    volume_id: i64,
    props: &Properties,
) -> Result<(), CatalogError> {
    conn.execute(
        "DELETE FROM volume_properties WHERE device_id = ?1 AND volume_id = ?2",
        params![device.0, volume_id],
    )?;
    let mut insert = conn.prepare_cached(
        "INSERT INTO volume_properties(device_id, volume_id, key, type, value)
         VALUES (?1, ?2, ?3, ?4, ?5)",
    )?;
    for (key, value) in props {
        // An empty value says nothing; the Agent omits unknown keys anyway.
        let Some((ty, v)) = encode(value) else {
            continue;
        };
        insert.execute(params![device.0, volume_id, key, ty, v])?;
    }
    Ok(())
}

/// A value's `type` column and SQLite value; `None` when it's empty.
pub(crate) fn encode(value: &PropertyValue) -> Option<(&'static str, rusqlite::types::Value)> {
    Some(match value.kind.as_ref()? {
        Kind::Int(i) => ("int", (*i).into()),
        Kind::Float(f) => ("float", (*f).into()),
        Kind::Text(t) => ("text", t.clone().into()),
        Kind::Flag(b) => ("flag", i64::from(*b).into()),
        Kind::TimeNs(t) => ("time", (*t).into()),
    })
}

/// Builds a value from a stored row; `None` for a type this version doesn't know.
pub(crate) fn decode(ty: &str, v: rusqlite::types::Value) -> Option<PropertyValue> {
    use rusqlite::types::Value as V;
    let kind = match (ty, v) {
        ("int", V::Integer(i)) => Kind::Int(i),
        ("float", V::Real(f)) => Kind::Float(f),
        #[allow(
            clippy::cast_precision_loss,
            reason = "SQLite may store a whole REAL as INTEGER"
        )]
        ("float", V::Integer(i)) => Kind::Float(i as f64),
        ("text", V::Text(t)) => Kind::Text(t),
        ("flag", V::Integer(i)) => Kind::Flag(i != 0),
        ("time", V::Integer(i)) => Kind::TimeNs(i),
        _ => return None,
    };
    Some(PropertyValue { kind: Some(kind) })
}

impl Catalog {
    /// All properties of one Volume, in key order (empty when it has none or doesn't exist).
    ///
    /// # Errors
    /// Database errors.
    pub fn volume_properties(
        &self,
        device: DeviceId,
        volume_id: i64,
    ) -> Result<Properties, CatalogError> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT key, type, value FROM volume_properties
             WHERE device_id = ?1 AND volume_id = ?2 ORDER BY key",
        )?;
        let rows = stmt.query_map(params![device.0, volume_id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, rusqlite::types::Value>(2)?,
            ))
        })?;
        let mut out = Properties::new();
        for row in rows {
            let (key, ty, v) = row?;
            if let Some(value) = decode(&ty, v) {
                out.insert(key, value);
            }
        }
        Ok(out)
    }
}
