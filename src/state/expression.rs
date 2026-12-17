//! Compile SMIL function calls to private XPath bindings. Keep the XML
//! data and returned strings out of the expression source.
use super::{Model, Schema};
use anyhow::{Context, Result, ensure};
use oxml::{
    ExpandedName, XPath,
    xpath::{EvalContext, Value},
};

#[derive(Clone, PartialEq)]
pub struct Expression {
    xpath: XPath,
    calls: Vec<(String, Option<Expression>)>,
}

impl Schema {
    pub(super) fn compile(&self, s: &str) -> Result<Expression> {
        ensure!(s.len() <= 4096, "state expression too large");
        let ns: Vec<_> = self
            .namespaces
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        Expression::compile(s, &ns, 0, &mut 32)
    }
}

// Scan XPath syntax, skipping quoted literals, including parentheses and
// function names that are just part of a string.
fn closing(s: &str) -> Result<usize> {
    let mut depth = 0;
    let mut quote = None;
    for (i, ch) in s.char_indices() {
        if quote == Some(ch) {
            quote = None;
        } else if quote.is_none() {
            match ch {
                '\'' | '"' => quote = Some(ch),
                '(' => depth += 1,
                ')' if depth == 0 => return Ok(i),
                ')' => depth -= 1,
                _ => {}
            }
        }
    }
    anyhow::bail!("unterminated state function")
}

impl Expression {
    fn compile(mut s: &str, ns: &[(&str, &str)], depth: usize, left: &mut usize) -> Result<Self> {
        ensure!(depth < 8, "nested SMIL functions too deep");
        let mut text = String::new();
        let mut calls = Vec::new();
        let mut boundary = true;
        while let Some(ch) = s.chars().next() {
            if matches!(ch, '\'' | '"') {
                let end = s[1..].find(ch).context("unterminated XPath string")? + 2;
                text.push_str(&s[..end]);
                s = &s[end..];
                boundary = true;
                continue;
            }
            ensure!(ch != '$', "XPath variables are not available");
            if boundary && s.starts_with("smil-") {
                let end = s
                    .find(|c: char| !c.is_ascii_alphanumeric() && c != '-')
                    .unwrap_or(s.len());
                if let Some(args) = s[end..].trim_start().strip_prefix('(') {
                    ensure!(*left > 0, "too many state functions");
                    *left -= 1;
                    let close = closing(args)?;
                    let arg = args[..close].trim();
                    let argument = if arg.is_empty() {
                        None
                    } else {
                        Some(Self::compile(arg, ns, depth + 1, left)?)
                    };
                    text.push_str(&format!("$rsmil{}", calls.len()));
                    calls.push((s[..end].to_owned(), argument));
                    s = &args[close + 1..];
                    boundary = true;
                    continue;
                }
            }
            boundary = !(ch.is_alphanumeric() || matches!(ch, '_' | '-' | '.' | ':'));
            text.push(ch);
            s = &s[ch.len_utf8()..];
        }
        Ok(Self {
            xpath: XPath::compile_with_namespaces_and_limits(&text, ns, &oxml::Limits::strict())?,
            calls,
        })
    }

    pub(super) fn evaluate(&self, model: &Model) -> Result<Value> {
        let mut context = EvalContext::new();
        for (i, (name, arg)) in self.calls.iter().enumerate() {
            let value = arg
                .as_ref()
                .map(|a| a.evaluate(model).map(|v| v.to_str(&model.doc)))
                .transpose()?;
            let result = model
                .device
                .as_ref()
                .context("missing device settings")?
                .function(name, value.as_deref())
                .context("unknown SMIL state function or wrong argument count")?;
            context = context.bind(ExpandedName::local(format!("rsmil{i}")), result);
        }
        let root = model.doc.root_element().context("missing state root")?;
        Ok(self.xpath.evaluate_from_with(&model.doc, root, &context)?)
    }
}
