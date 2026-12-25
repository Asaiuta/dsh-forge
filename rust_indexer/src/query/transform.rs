//! Read-only reductions over bounded rows. Keys preserve JSON type and distinguish missing from null.
use super::{field, json_bytes, project_fields, V2Error, MAX_ROWS};
use crate::dsl::{JoinKind, QueryStep};
use serde_json::{json, Value};
use std::cmp::Ordering;
use std::collections::HashMap;

const MAX_JOIN_BYTES: usize = 8 * 1024 * 1024;

fn invalid(message: impl Into<String>) -> V2Error {
    V2Error::eparam(message.into(), "check the fields and types on the input rows")
}

fn cmp(a: Option<&Value>, b: Option<&Value>, desc: bool) -> Ordering {
    // Missing and null keys always sort last. Stable sort retains source order on ties.
    let a = a.filter(|v| !v.is_null());
    let b = b.filter(|v| !v.is_null());
    let (Some(a), Some(b)) = (a, b) else {
        return b.is_some().cmp(&a.is_some());
    };
    let rank = |v: &Value| match v {
        Value::Bool(_) => 0,
        Value::Number(_) => 1,
        Value::String(_) => 2,
        _ => 3,
    };
    let order = match (a, b) {
        (Value::Number(a), Value::Number(b)) => {
            match (a.as_u64(), b.as_u64(), a.as_i64(), b.as_i64()) {
                (Some(x), Some(y), _, _) => x.cmp(&y),
                (_, _, Some(x), Some(y)) => x.cmp(&y),
                _ => a
                    .as_f64()
                    .unwrap_or(f64::NAN)
                    .total_cmp(&b.as_f64().unwrap_or(f64::NAN)),
            }
        }
        (Value::String(a), Value::String(b)) => a.cmp(b),
        (Value::Bool(a), Value::Bool(b)) => a.cmp(b),
        _ => rank(a).cmp(&rank(b)),
    };
    if desc {
        order.reverse()
    } else {
        order
    }
}

fn aggregate(rows: &[Value], specs: &[(String, String)]) -> Result<Value, V2Error> {
    let mut result = json!({"count": rows.len()});
    for (key, path) in specs {
        let mut sum = 0.0;
        let mut integer = Some(0i128);
        let mut extreme: Option<&Value> = None;
        for row in rows {
            let value = field(row, path).filter(|v| v.is_number()).ok_or_else(|| {
                invalid(format!("aggregate requires a number in every {path} field"))
            })?;
            let number = value.as_f64().ok_or_else(|| {
                invalid(format!(
                    "aggregate requires a finite number in every {path} field"
                ))
            })?;
            sum += number;
            integer = integer.and_then(|n| {
                value
                    .as_i64()
                    .map(i128::from)
                    .or_else(|| value.as_u64().map(i128::from))
                    .map(|v| v + n)
            });
            if extreme.is_none() || cmp(Some(value), extreme, key == "max") == Ordering::Less {
                extreme = Some(value);
            }
        }
        result[key] = match key.as_str() {
            "sum" => {
                if let Some(total) = integer {
                    serde_json::to_value(total)
                        .map_err(|_| invalid("integer sum is out of range"))?
                } else if !sum.is_finite() {
                    return Err(invalid("aggregate overflow"));
                } else {
                    json!(sum)
                }
            }
            "avg" if !sum.is_finite() => return Err(invalid("aggregate overflow")),
            "avg" if !rows.is_empty() => json!(sum / (rows.len() as f64)),
            _ => extreme.cloned().unwrap_or(Value::Null),
        };
    }
    Ok(result)
}

pub fn reduce(mut rows: Vec<Value>, step: &QueryStep) -> Result<Vec<Value>, V2Error> {
    match step {
        QueryStep::Count => Ok(vec![json!({"count": rows.len()})]),
        QueryStep::GroupBy(fields) | QueryStep::Distinct(fields) => {
            let grouped = matches!(step, QueryStep::GroupBy(_));
            let keys = if fields.is_empty() {
                rows
            } else {
                project_fields(&rows, fields)?
            };
            let mut indexes = HashMap::<Value, usize>::new();
            let mut out = Vec::<Value>::new();
            for mut key in keys {
                if let Some(i) = indexes.get(&key) {
                    if grouped {
                        out[*i]["count"] = json!(out[*i]["count"].as_u64().unwrap_or(0) + 1);
                    }
                } else {
                    indexes.insert(key.clone(), out.len());
                    if grouped {
                        key["count"] = json!(1);
                    }
                    out.push(key);
                }
            }
            if grouped {
                out.sort_by_key(|v| std::cmp::Reverse(v["count"].as_u64()));
            }
            Ok(out)
        }
        QueryStep::SortBy { field: path, desc } => {
            if !rows.is_empty() && !rows.iter().any(|row| field(row, path).is_some()) {
                return Err(super::missing_fields(&rows, &[path.as_str()]));
            }
            if rows
                .iter()
                .filter_map(|r| field(r, path))
                .any(|v| v.is_array() || v.is_object())
            {
                return Err(invalid("sort keys must be scalar"));
            }
            rows.sort_by(|a, b| cmp(field(a, path), field(b, path), *desc));
            Ok(rows)
        }
        QueryStep::Top { count, by } => {
            if let Some(path) = by.as_deref() {
                if !rows.is_empty() && !rows.iter().any(|row| field(row, path).is_some()) {
                    return Err(super::missing_fields(&rows, &[path]));
                }
                if rows
                    .iter()
                    .filter_map(|r| field(r, path))
                    .any(|v| v.is_array() || v.is_object())
                {
                    return Err(invalid("sort keys must be scalar"));
                }
                rows.sort_by(|a, b| cmp(field(a, path), field(b, path), true));
            }
            rows.truncate(*count);
            Ok(rows)
        }
        QueryStep::Aggregate { specs } => Ok(vec![aggregate(&rows, specs)?]),
        _ => Err(invalid(format!("unsupported transform op {}", step.op_name()))),
    }
}

pub fn join(
    left: Vec<Value>,
    right: Vec<Value>,
    on: &str,
    right_field: Option<&str>,
    kind: &JoinKind,
) -> Result<Vec<Value>, V2Error> {
    let other = right_field.unwrap_or(on);
    for (rows, key) in [(&left, on), (&right, other)] {
        if !rows.is_empty() && !rows.iter().any(|row| field(row, key).is_some()) {
            return Err(super::missing_fields(rows, &[key]));
        }
    }
    let outer = *kind == JoinKind::Left;
    let mut lookup = HashMap::<&Value, Vec<(&Value, usize)>>::new();
    for row in &right {
        if let Some(key) = field(row, other).filter(|v| !v.is_null()) {
            lookup.entry(key).or_default().push((row, json_bytes(row)));
        }
    }
    let mut result = Vec::new();
    let mut bytes = 0;
    for row in &left {
        if row.get("joined").is_some() {
            return Err(invalid(
                "project away the previous joined field before joining again",
            ));
        }
        let matches = field(row, on).and_then(|k| lookup.get(k));
        let left_bytes = json_bytes(row);
        let missing = [(&Value::Null, 4)];
        let rows = matches
            .map(Vec::as_slice)
            .unwrap_or(if outer { &missing } else { &[] });
        for (rhs, size) in rows {
            bytes += left_bytes + size + 10;
            if result.len() >= MAX_ROWS || bytes > MAX_JOIN_BYTES {
                return Err(V2Error::epage(
                    "join exceeds 20000 rows or 8 MiB",
                    "filter the left side or narrow the right lookup",
                ));
            }
            let mut output = row.clone();
            output["joined"] = (*rhs).clone();
            result.push(output);
        }
    }
    Ok(result)
}
