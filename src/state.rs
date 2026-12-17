//! SMIL UserState. The XML model belongs to a playback run. Expressions
//! cannot dereference URLs or access the playlist's document tree.
mod expression;
pub mod links;
pub mod template;
use anyhow::{Context, Result, bail, ensure};
pub use expression::Expression;
use oxml::{Document, NodeId, NodeKind, xpath::Value};
use roxmltree::Node;

pub const MAX_BYTES: usize = 256 * 1024;
const MAX_NODES: usize = 4096;
const MAX_DEPTH: usize = 48;

#[derive(Clone)]
pub struct Model {
    pub links: Option<Box<links::Routes>>,
    doc: Document,
    pub device: Option<std::sync::Arc<crate::content::Tests>>,
    pub watches: Vec<Expression>,
    bytes: usize,
    nodes: usize,
}

#[derive(Default)]
pub struct Schema {
    id: Option<String>,
    pub watches: Vec<Expression>,
    namespaces: Vec<(String, String)>,
}

impl Schema {
    pub fn read(&mut self, state: Node, external: Option<&str>) -> Result<Model> {
        crate::playlist::attributes(state, &["language", "src"])?;
        ensure!(
            state
                .attribute("language")
                .unwrap_or("http://www.w3.org/TR/1999/REC-xpath-19991116")
                .trim_end_matches('/')
                == "http://www.w3.org/TR/1999/REC-xpath-19991116",
            "unsupported state language"
        );
        self.id = state
            .attribute("id")
            .or_else(|| state.attribute(("http://www.w3.org/XML/1998/namespace", "id")))
            .map(str::to_owned);
        if let Some(xml) = external {
            return self.external(xml);
        }
        let mut roots = state.children().filter(Node::is_element);
        let Some(root) = roots.next() else {
            return Ok(Model::empty());
        };
        ensure!(roots.next().is_none(), "state needs a single XML root");
        self.read_root(root)
    }

    pub fn external(&mut self, xml: &str) -> Result<Model> {
        ensure!(xml.len() <= MAX_BYTES, "state exceeds 256 KiB");
        let doc = roxmltree::Document::parse_with_options(
            xml,
            roxmltree::ParsingOptions {
                nodes_limit: (MAX_NODES + 1) as u32,
                ..Default::default()
            },
        )
        .context("invalid state XML")?;
        self.read_root(doc.root_element())
    }

    fn read_root(&mut self, root: Node) -> Result<Model> {
        ensure!(
            root.range().len() <= MAX_BYTES && root.descendants().len() <= MAX_NODES,
            "state exceeds size limit"
        );
        self.namespaces = root
            .namespaces()
            .filter_map(|ns| Some((ns.name()?.to_owned(), ns.uri().to_owned())))
            .collect();
        ensure!(
            self.namespaces
                .iter()
                .map(|(k, v)| k.len() + v.len())
                .sum::<usize>()
                <= 4096
                && self.namespaces.len() <= 64,
            "state namespace declarations too large"
        );
        let mut doc = Document::empty();
        let parent = doc.root();
        copy(root, &mut doc, parent, 1)?;
        let nodes = doc.nodes().count();
        ensure!(nodes <= MAX_NODES, "too many state nodes");
        Ok(Model {
            watches: Vec::new(),
            links: None,
            device: None,
            doc,
            bytes: root.range().len(),
            nodes,
        })
    }

    pub fn change(&mut self, s: &str) -> Result<Option<crate::timing::Time>> {
        use crate::timing::{Input, Time, offset};
        let Some((id, tail)) = s.trim().split_once(".stateChange(") else {
            return Ok(None);
        };
        ensure!(self.id.as_deref() == Some(id), "unknown stateChange source");
        let (path, delay) = tail.rsplit_once(')').context("invalid stateChange")?;
        let watch = self.compile(path)?;
        let index = if let Some(i) = self.watches.iter().position(|x| x == &watch) {
            i
        } else {
            ensure!(self.watches.len() < 32, "too many stateChange selectors");
            self.watches.push(watch);
            self.watches.len() - 1
        };
        Ok(Some(Time::Input(Input::StateChange(index), offset(delay)?)))
    }

    pub fn guard(&self, n: Node) -> Option<Box<Expression>> {
        // StateTest requires ignoring an unresolvable expression.
        n.attribute("expr")
            .and_then(|s| self.compile(s).ok())
            .map(Box::new)
    }

    pub fn edit(&self, n: Node) -> Result<Edit> {
        let mut allowed = vec!["begin", "end", "dur", "repeatCount", "repeatDur", "ref"];
        let name = n.tag_name().name();
        if name != "delvalue" {
            allowed.push("value");
        }
        if name == "newvalue" {
            allowed.extend(["name", "where"]);
        }
        crate::playlist::attributes(n, &allowed)?;
        ensure!(
            !n.children().any(|c| crate::metadata::element(&c)),
            "unexpected state action content"
        );
        let target = self.compile(n.attribute("ref").context("state action requires ref")?)?;
        let value = || {
            self.compile(
                n.attribute("value")
                    .context("state action requires value")?,
            )
        };
        let operation = match name {
            "delvalue" => Operation::Delete,
            "setvalue" => Operation::Set(value()?),
            "newvalue" => {
                let name = n.attribute("name").context("newvalue requires name")?;
                let position = match n.attribute("where").unwrap_or("child") {
                    "child" => Position::Child,
                    "before" => Position::Before,
                    "after" => Position::After,
                    _ => bail!("invalid newvalue position"),
                };
                let (ns, local) = if let Some((prefix, local)) = name.split_once(':') {
                    (
                        Some(
                            self.namespaces
                                .iter()
                                .find(|(k, _)| k == prefix)
                                .context("unknown newvalue namespace")?
                                .1
                                .clone(),
                        ),
                        local,
                    )
                } else {
                    (None, name)
                };
                ensure!(
                    !local.is_empty() && local.len() <= 256,
                    "invalid newvalue name"
                );
                Operation::Add(ns, local.into(), position, value()?)
            }
            _ => unreachable!(),
        };
        Ok(Edit { target, operation })
    }
}

// Copy expanded names from the already parsed playlist, including namespaces
// declared by ancestors outside the state payload.
fn copy(n: Node, doc: &mut Document, parent: NodeId, depth: usize) -> Result<()> {
    ensure!(depth <= MAX_DEPTH, "state tree too deep");
    let id = doc.append_element(parent, n.tag_name().namespace(), n.tag_name().name())?;
    for attr in n.attributes() {
        doc.set_attribute(id, attr.namespace(), attr.name(), attr.value())?;
    }
    for c in n.children() {
        if c.is_element() {
            copy(c, doc, id, depth + 1)?;
        } else if c.is_text() {
            doc.append_text(id, c.text().unwrap_or_default())?;
        } else if c.is_comment() {
            doc.append_comment(id, c.text().unwrap_or_default())?;
        }
    }
    Ok(())
}

pub struct Edit {
    target: Expression,
    operation: Operation,
}
enum Operation {
    Set(Expression),
    Add(Option<String>, String, Position, Expression),
    Delete,
}
enum Position {
    Child,
    Before,
    After,
}

impl Model {
    pub fn empty() -> Self {
        Self {
            watches: Vec::new(),
            links: None,
            device: None,
            doc: oxml::parse("<data/>").expect("empty state"),
            nodes: 2,
            bytes: 0,
        }
    }

    fn eval(&self, x: &Expression) -> Result<Value> {
        x.evaluate(self)
    }

    pub fn accepts(&self, x: &Expression) -> bool {
        self.eval(x).map_or(true, |v| v.to_boolean())
    }

    fn watchers(&self, node: NodeId) -> u32 {
        let mut mask = 0;
        for (i, path) in self.watches.iter().enumerate() {
            if self
                .eval(path)
                .is_ok_and(|v| v.nodes().is_some_and(|ids| ids.contains(&node)))
            {
                mask |= 1 << i;
            }
        }
        mask
    }

    pub fn apply(&mut self, edit: &Edit) -> Result<u32> {
        let selected = self.eval(&edit.target)?;
        let Some(&[node]) = selected.nodes() else {
            bail!("state ref must match exactly one node")
        };
        let parent = self.doc.parent(node).context("cannot edit document root")?;
        let value = match &edit.operation {
            Operation::Delete => {
                ensure!(
                    Some(node) != self.doc.root_element(),
                    "cannot delete state root"
                );
                let changed = self.watchers(node);
                self.doc.remove(node)?;
                self.measure();
                return Ok(changed);
            }
            Operation::Set(x) | Operation::Add(_, _, _, x) => self.eval(x)?.to_str(&self.doc),
        };
        ensure!(value.len() <= 65536, "state value too large");
        if self.bytes + value.len() > MAX_BYTES || self.nodes + 2 > MAX_NODES {
            self.measure();
        }
        ensure!(
            self.bytes + value.len() <= MAX_BYTES && self.nodes + 2 <= MAX_NODES,
            "state limit reached"
        );
        let mut changed = 0;
        let mut target = node;
        if matches!(edit.operation, Operation::Set(_)) {
            if selected.to_str(&self.doc) == value {
                return Ok(0);
            }
            changed = self.watchers(node);
        }
        match &edit.operation {
            Operation::Set(_) => match self.doc.kind(node) {
                Some(NodeKind::Text(_)) => self.doc.set_text(node, &value)?,
                Some(NodeKind::Attr(attr)) => {
                    let name = self
                        .doc
                        .name(attr.name)
                        .context("missing attribute")?
                        .clone();
                    self.doc.set_attribute(
                        parent,
                        name.namespace.as_deref(),
                        &name.local,
                        &value,
                    )?;
                }
                Some(NodeKind::Element { .. }) => match self.doc.children(node) {
                    [] => {
                        self.doc.append_text(node, &value)?;
                        self.nodes += 1;
                    }
                    &[text] => self.doc.set_text(text, &value)?,
                    _ => bail!("setvalue requires simple content"),
                },
                _ => bail!("unsupported state target"),
            },
            Operation::Add(ns, name, position, _) => {
                let (container, index) = match position {
                    Position::Child => (node, None),
                    Position::Before | Position::After => {
                        let index = self
                            .doc
                            .children(parent)
                            .iter()
                            .position(|id| *id == node)
                            .context("expected sibling")?;
                        (
                            parent,
                            Some(index + usize::from(matches!(position, Position::After))),
                        )
                    }
                };
                let mut depth = 0;
                let mut cursor = Some(container);
                while let Some(id) = cursor {
                    depth += 1;
                    cursor = self.doc.parent(id);
                }
                ensure!(depth <= MAX_DEPTH, "state tree too deep");
                let child = self.doc.append_element(container, ns.as_deref(), name)?;
                self.doc.append_text(child, &value)?;
                if let Some(index) = index {
                    self.doc.insert_at(container, index, child)?;
                }
                target = child;
                self.nodes += 2;
            }
            Operation::Delete => unreachable!(),
        }
        self.bytes += value.len();
        Ok(changed | self.watchers(target))
    }

    fn measure(&mut self) {
        self.bytes = 0;
        self.nodes = 0;
        for id in self.doc.nodes() {
            self.nodes += 1;
            self.bytes += match self.doc.kind(id) {
                Some(NodeKind::Text(s) | NodeKind::Comment(s)) => s.len(),
                Some(NodeKind::Attr(a)) => a.value.len(),
                _ => 0,
            };
        }
    }
}
