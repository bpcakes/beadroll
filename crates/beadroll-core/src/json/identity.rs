use super::Value;

fn scalar(value: &Value) -> bool {
    !matches!(value, Value::Array(_) | Value::Object(_))
}

fn same_scalar(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Float(x), Value::Float(y)) => x.to_bits() == y.to_bits(),
        (Value::Null | Value::Bool(_) | Value::Int(_) | Value::Str(_), _) => a == b,
        _ => false,
    }
}

/// Compares object members in order and floats by their bits.
pub fn identical(a: &Value, b: &Value) -> bool {
    if scalar(a) {
        return same_scalar(a, b);
    }
    if let (Value::Object(x), Value::Object(y)) = (a, b)
        && x.len() == y.len()
        && x.values().all(scalar)
    {
        return x
            .iter()
            .zip(y.iter())
            .all(|((key, value), (other_key, other))| {
                key == other_key && same_scalar(value, other)
            });
    }
    let mut stack = vec![(a, b)];
    while let Some((a, b)) = stack.pop() {
        match (a, b) {
            (Value::Array(x), Value::Array(y)) if x.len() == y.len() => {
                stack.extend(x.iter().zip(y.iter()));
            }
            (Value::Object(x), Value::Object(y)) if x.len() == y.len() => {
                for ((key, value), (other_key, other)) in x.iter().zip(y.iter()) {
                    if key != other_key {
                        return false;
                    }
                    stack.push((value, other));
                }
            }
            _ if same_scalar(a, b) => {}
            _ => return false,
        }
    }
    true
}

pub fn all_identical(a: &[Value], b: &[Value]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(a, b)| identical(a, b))
}
