//! SMIL StateInterpolation. Resolve each XPath once, without expanding
//! braces found in the resulting data or interpreting them as XML.
use super::{Expression, Model, Schema};
use anyhow::{Result, ensure};

pub struct Template {
    parts: Vec<Part>,
}
struct Part {
    text: String,
    expression: Option<Expression>,
}

pub fn dynamic(value: &str) -> bool {
    value.contains('{') || value.contains("}}")
}

fn close(value: &str) -> Option<usize> {
    let mut quote = None;
    for (i, c) in value.char_indices() {
        if quote == Some(c) {
            quote = None;
        } else if quote.is_none() {
            match c {
                '}' => return Some(i),
                '\'' | '"' => quote = Some(c),
                _ => {}
            }
        }
    }
    None
}

impl Template {
    pub fn parse(mut value: &str, schema: &Schema) -> Result<Self> {
        ensure!(value.len() <= 16 * 1024, "attribute template too long");
        let mut parts = Vec::new();
        let mut literal = String::new();
        while let Some(i) = value.find(['{', '}']) {
            literal.push_str(&value[..i]);
            value = &value[i..];
            if value.starts_with("{{") || value.starts_with("}}") {
                literal.push(value.as_bytes()[0] as char);
                value = &value[2..];
                continue;
            }
            if value.starts_with('}') {
                literal.push('}');
                value = &value[1..];
                continue;
            }
            let Some(end) = close(&value[1..]) else { break };
            if !literal.is_empty() {
                parts.push(Part {
                    text: std::mem::take(&mut literal),
                    expression: None,
                });
            }
            ensure!(parts.len() < 64, "too many attribute substitutions");
            parts.push(Part {
                text: value[..end + 2].into(),
                expression: schema.compile(&value[1..end + 1]).ok(),
            });
            value = &value[end + 2..];
        }
        literal.push_str(value);
        if !literal.is_empty() {
            parts.push(Part {
                text: literal,
                expression: None,
            });
        }
        Ok(Self { parts })
    }

    pub fn render(&self, model: &Model) -> Result<String> {
        let mut result = String::new();
        for part in &self.parts {
            // An unresolvable expression stays verbatim (SMIL 3.0 §13.8).
            let replacement = part
                .expression
                .as_ref()
                .and_then(|x| model.eval(x).ok())
                .map(|v| v.to_str(&model.doc));
            let value = replacement.as_deref().unwrap_or(&part.text);
            ensure!(
                result.len() + value.len() <= 16 * 1024,
                "expanded attribute exceeds 16 KiB"
            );
            result.push_str(value);
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn quotes_escapes_and_failed_expressions_keep_their_boundaries() {
        let mut schema = Schema::default();
        let model = schema
            .external("<data><name>🍋{1+2}</name></data>")
            .unwrap();
        let t = Template::parse(
            "{{{name}}}/{concat('}', 'é')}/{unknown()}/{1+2}/{bad[}",
            &schema,
        )
        .unwrap();
        assert_eq!(
            t.render(&model).unwrap(),
            "{🍋{1+2}}/}é/{unknown()}/3/{bad[}"
        );
        let large = schema
            .external(&format!("<data>{}</data>", "a".repeat(8193)))
            .unwrap();
        assert!(
            Template::parse("{.}{.}", &schema)
                .unwrap()
                .render(&large)
                .is_err()
        );
    }
}
