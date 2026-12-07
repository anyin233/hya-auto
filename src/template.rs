//! `{{a.b.c}}` placeholders resolved against an event's JSON context.

use serde_json::Value;

/// Replace each `{{path}}` with the value at that dotted path.
/// Strings insert as-is, other values as JSON, and missing paths as nothing.
pub fn render(template: &str, context: &Value) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(start) = rest.find("{{") {
        let Some(len) = rest[start + 2..].find("}}") else {
            break;
        };
        out.push_str(&rest[..start]);
        let path = rest[start + 2..start + 2 + len].trim();
        let value = path
            .split('.')
            .try_fold(context, |v, key| match v {
                Value::Array(items) => key.parse::<usize>().ok().and_then(|i| items.get(i)),
                _ => v.get(key),
            })
            .unwrap_or(&Value::Null);
        match value {
            Value::Null => {}
            Value::String(s) => out.push_str(s),
            Value::Array(_) | Value::Object(_) => {
                out.push_str(&serde_json::to_string_pretty(value).unwrap_or_default());
            }
            other => out.push_str(&other.to_string()),
        }
        rest = &rest[start + 2 + len + 2..];
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn renders_paths() {
        let ctx = json!({ "repo": "o/r", "issue": { "number": 3, "labels": [{ "name": "bug" }] }, "body": { "a": 1 } });
        assert_eq!(
            render(
                "{{repo}}#{{ issue.number }} {{issue.labels.0.name}} {{missing.x}}|{{body}}",
                &ctx
            ),
            "o/r#3 bug |{\n  \"a\": 1\n}"
        );
        assert_eq!(render("no {{ closing", &ctx), "no {{ closing");
    }
}
