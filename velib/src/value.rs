use std::collections::HashMap;
use zbus::zvariant::{OwnedValue, Value};

/// Item values by path, as GetItems returns them and ItemsChanged updates them.
pub type Items = HashMap<String, OwnedValue>;
/// What GetItems returns and ItemsChanged carries: per path, "Value" and "Text".
pub type ItemDict = HashMap<String, HashMap<String, OwnedValue>>;

/// A number from an item value; invalid items are empty arrays.
pub fn number(v: &Value) -> Option<f64> {
    Some(match v {
        Value::U8(x) => *x as f64,
        Value::I16(x) => *x as f64,
        Value::U16(x) => *x as f64,
        Value::I32(x) => *x as f64,
        Value::U32(x) => *x as f64,
        Value::I64(x) => *x as f64,
        Value::U64(x) => *x as f64,
        Value::F64(x) => *x,
        Value::Value(inner) => return number(inner),
        _ => return None,
    })
}

/// GetText of a number with its unit, for [`crate::Batch::text`], such as "7.0 A".
pub fn unit(decimals: usize, symbol: &'static str) -> impl Fn(&Value) -> String + Send + Sync {
    move |v: &Value| format!("{:.decimals$} {symbol}", number(v).unwrap_or_default())
}

/// The values out of an item dictionary, by path with a leading slash: Node-RED's virtual devices leave it out in some of their
/// ItemsChanged.
pub fn values(dict: ItemDict) -> Items {
    dict.into_iter()
        .filter_map(|(path, mut item)| {
            let path = if path.starts_with('/') { path } else { format!("/{path}") };
            Some((path, item.remove("Value")?))
        })
        .collect()
}
