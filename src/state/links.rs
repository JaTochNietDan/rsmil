//! StateInterpolation for local links. Share the immutable routing table
//! across runs, but keep resolved destinations local to each presentation.
use super::{Model, Schema, template::Template};
use crate::timing::{Input, Tick};
use anyhow::{Context, Result};
use roxmltree::{Document, Node, NodeId};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

#[derive(Clone, Copy)]
pub struct Ancestor {
    pub slot: usize,
    pub first: Tick,
    pub limit: Tick,
}

pub struct Destination {
    pub first: Tick,
    // The route is shared by every link pointing to this destination.
    pub path: Box<[Ancestor]>,
}

#[derive(Default)]
pub struct Plan {
    pub seeks: HashMap<Input, Arc<Destination>>,
    templates: HashMap<NodeId, Template>,
    manual: HashSet<NodeId>,
    pub targets: HashMap<String, NodeId>,
    outgoing: HashMap<NodeId, Vec<NodeId>>,
    fixed: HashMap<NodeId, NodeId>,
}

#[derive(Clone)]
pub struct Routes {
    plan: Arc<Plan>,
    selected: HashMap<NodeId, NodeId>,
    pub shift: Tick,
    // Reconstructing a timeline can enter the same onLoad link again.
    followed: HashSet<Input>,
}

impl Plan {
    pub fn has_templates(&self) -> bool {
        !self.templates.is_empty()
    }

    pub fn add(&mut self, link: Node, schema: &Schema) -> Result<()> {
        let href = link.attribute("href").context("missing link destination")?;
        self.templates
            .insert(link.id(), Template::parse(href, schema)?);
        if link.attribute("actuate") != Some("onLoad") {
            self.manual.insert(link.id());
        }
        Ok(())
    }

    pub fn finish(
        mut self,
        doc: &Document,
        sources: &HashSet<(NodeId, NodeId)>,
    ) -> Result<Box<Routes>> {
        let targets: HashSet<_> = self.targets.values().copied().collect();
        for &(link, source) in sources {
            if self.templates.is_empty() || self.manual.contains(&link) {
                continue;
            }
            if let Some(id) = crate::area::destination(doc.get_node(link).unwrap())? {
                self.fixed.insert(
                    link,
                    *self
                        .targets
                        .get(id)
                        .context("missing automatic link target")?,
                );
            }
            for parent in doc.get_node(source).unwrap().ancestors() {
                if targets.contains(&parent.id()) {
                    self.outgoing.entry(parent.id()).or_default().push(link);
                }
            }
        }
        Ok(Box::new(Routes {
            plan: Arc::new(self),
            selected: HashMap::new(),
            followed: HashSet::new(),
            shift: 0,
        }))
    }
}

impl Routes {
    pub fn inputs(&self) -> impl Iterator<Item = Input> + '_ {
        self.plan.manual.iter().copied().map(Input::Activate).chain(
            self.plan
                .seeks
                .keys()
                .copied()
                .filter(|k| matches!(k, Input::Activate(_))),
        )
    }

    pub fn seek(&mut self, input: Input, automatic: bool) -> Option<&Destination> {
        let destination = self.plan.seeks.get(&input)?;
        if automatic {
            if !self.followed.insert(input) {
                return None;
            }
        } else {
            self.followed.clear();
        }
        Some(destination)
    }
    pub fn settled(&mut self) {
        self.followed.clear();
    }

    pub fn destination(&self, link: NodeId) -> Option<NodeId> {
        self.selected.get(&link).copied()
    }

    // A new automatic destination must not lead back to the same cue,
    // including via static links or nested timing containers.
    fn cyclic(&self, link: NodeId, target: NodeId) -> bool {
        let mut todo = vec![target];
        let mut seen = HashSet::new();
        while let Some(node) = todo.pop() {
            if !seen.insert(node) {
                continue;
            }
            for edge in self.plan.outgoing.get(&node).into_iter().flatten() {
                if *edge == link {
                    return true;
                }
                if let Some(next) = self
                    .plan
                    .fixed
                    .get(edge)
                    .or_else(|| self.selected.get(edge))
                {
                    todo.push(*next);
                }
            }
        }
        false
    }
}

impl Model {
    // Static onLoad links dispatch by source. Dynamic links share one
    // internal trigger per waiting destination, independent of link count.
    pub fn cue_link(&mut self, link: NodeId) -> Option<NodeId> {
        let Some(template) = self
            .links
            .as_ref()
            .and_then(|r| r.plan.templates.get(&link))
        else {
            return Some(link);
        };
        let value = template.render(self).ok();
        let routes = self.links.as_mut().unwrap();
        routes.selected.remove(&link);
        let Some(target) = value
            .as_deref()
            .and_then(|s| s.strip_prefix('#'))
            .and_then(|id| routes.plan.targets.get(id))
            .copied()
        else {
            eprintln!("Ignoring unresolved local SMIL link");
            return None;
        };
        let automatic = !routes.plan.manual.contains(&link);
        if automatic && routes.cyclic(link, target) {
            eprintln!("Ignoring cyclic automatic SMIL link");
            return None;
        }
        routes.selected.insert(link, target);
        automatic.then_some(target)
    }
}
