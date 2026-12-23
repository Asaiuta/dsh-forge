//! Read-only reductions over bounded rows. Keys preserve JSON type and distinguish missing from null.
use super::{field, json_bytes, validate_path, V2Error, MAX_ROWS};
use serde_json::{json, Map, Value};
use std::cmp::Ordering;
use std::collections::HashMap;

const MAX_JOIN_BYTES: usize = 8 * 1024 * 1024;
const EXAMPLE: &str = r#"use search("TODO") | groupBy(path) | top(10, by=count)"#;

pub fn supports(op: &str) -> bool {
    matches!(
        op,
        "count" | "groupBy" | "distinct" | "sortBy" | "top" | "aggregate" | "join"
    )
}

fn invalid(message: impl Into<String>) -> V2Error {
    V2Error::eparam(message.into(), EXAMPLE)
}

pub fn validate(step: &Value) -> Result<(), V2Error> {
    let op = step["op"].as_str().unwrap();
    let operand = match op {
        "count" => "",
        "groupBy" | "distinct" => "fields",
        _ => "args",
    };
    if step
        .as_object()
        .unwrap()
        .iter()
        .any(|(k, v)| k != "op" && (operand.is_empty() || k != operand) && !v.is_null())
    {
        return Err(invalid(format!("unexpected {op} operand")));
    }
    if op == "count" {
        return Ok(());
    }
    if operand == "fields" {
        let fields = step["fields"]
            .as_array()
            .ok_or_else(|| invalid("expected field names"))?;
        if op == "distinct" && fields.is_empty() {
            return Ok(());
        }
        if op == "groupBy" && fields.iter().any(|v| v == "count") {
            return Err(invalid("groupBy reserves count for the group size"));
        }
        super::project(&[], &step["fields"])?;
        return Ok(());
    }
    let args = step["args"]
        .as_object()
        .ok_or_else(|| invalid(format!("{op} requires arguments")))?;
    let allowed: &[&str] = match op {
        "sortBy" => &["field", "desc"],
        "top" => &["count", "by"],
        "aggregate" => &["sum", "avg", "min", "max"],
        "join" => &["source", "on", "right", "kind"],
        _ => unreachable!(),
    };
    for (key, v) in args {
        if !allowed.contains(&key.as_str())
            || !match key.as_str() {
                "desc" => v.is_boolean(),
                "count" => v.as_u64().is_some_and(|n| n <= MAX_ROWS as u64),
                "kind" => matches!(v.as_str(), Some("inner" | "left")),
                "source" => v.is_object(),
                _ => v.as_str().is_some_and(validate_path),
            }
        {
            return Err(invalid(format!("invalid {op} argument {key}")));
        }
    }
    match op {
        "sortBy" if !args.contains_key("field") => return Err(invalid("sortBy needs a field")),
        "top" if !args.contains_key("count") => return Err(invalid("top needs an integer count")),
        "aggregate" if args.is_empty() => {
            return Err(invalid("use aggregate(sum=count, max=count)"))
        }
        "join" => {
            let source = &step["args"]["source"];
            if !matches!(
                source["op"].as_str(),
                Some(
                    "files"
                        | "search"
                        | "symbols"
                        | "refs"
                        | "outline"
                        | "graph"
                        | "unit"
                        | "unitCallers"
                        | "slice"
                )
            ) || !args.contains_key("on")
            {
                return Err(invalid("join needs a read-only lookup and on=field"));
            }
            crate::query_contract::validate(std::slice::from_ref(source))?;
        }
        _ => (),
    }
    Ok(())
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
                _ => a.as_f64().unwrap().total_cmp(&b.as_f64().unwrap()),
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

fn aggregate(rows: &[Value], args: &Map<String, Value>) -> Result<Value, V2Error> {
    let mut result = json!({"count":rows.len()});
    for (key, path) in args {
        let path = path.as_str().unwrap();
        let mut sum = 0.0;
        let mut integer = Some(0i128);
        let mut extreme: Option<&Value> = None;
        for row in rows {
            let value = field(row, path).filter(|v| v.is_number()).ok_or_else(|| {
                invalid(format!("aggregate requires a number in every {path} field"))
            })?;
            let number = value.as_f64().unwrap();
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
            "sum" if integer.is_some() => serde_json::to_value(integer.unwrap())
                .map_err(|_| invalid("integer sum is out of range"))?,
            "sum" | "avg" if !sum.is_finite() => return Err(invalid("aggregate overflow")),
            "sum" => json!(sum),
            "avg" if !rows.is_empty() => json!(sum / (rows.len() as f64)),
            _ => extreme.cloned().unwrap_or(Value::Null),
        };
    }
    Ok(result)
}

pub fn reduce(mut rows: Vec<Value>, step: &Value) -> Result<Vec<Value>, V2Error> {
    let op = step["op"].as_str().unwrap();
    let args = &step["args"];
    match op {
        "count" => Ok(vec![json!({"count":rows.len()})]),
        "groupBy" | "distinct" => {
            let grouped = op == "groupBy";
            let keys = if step["fields"].as_array().unwrap().is_empty() {
                rows
            } else {
                super::project(&rows, &step["fields"])?
            };
            let mut indexes = HashMap::<Value, usize>::new();
            let mut out = Vec::<Value>::new();
            for mut key in keys {
                if let Some(i) = indexes.get(&key) {
                    if grouped {
                        out[*i]["count"] = json!(out[*i]["count"].as_u64().unwrap() + 1);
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
        "sortBy" | "top" => {
            if let Some(path) = args["field"].as_str().or_else(|| args["by"].as_str()) {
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
                let desc = op == "top" || args["desc"] == true;
                rows.sort_by(|a, b| cmp(field(a, path), field(b, path), desc));
            }
            if op == "top" {
                rows.truncate(args["count"].as_u64().unwrap() as usize);
            }
            Ok(rows)
        }
        "aggregate" => Ok(vec![aggregate(&rows, args.as_object().unwrap())?]),
        _ => unreachable!(),
    }
}

pub fn join(left: Vec<Value>, right: Vec<Value>, args: &Value) -> Result<Vec<Value>, V2Error> {
    let on = args["on"].as_str().unwrap();
    let other = args["right"].as_str().unwrap_or(on);
    for (rows, key) in [(&left, on), (&right, other)] {
        if !rows.is_empty() && !rows.iter().any(|row| field(row, key).is_some()) {
            return Err(super::missing_fields(rows, &[key]));
        }
    }
    let outer = args["kind"] == "left";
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
