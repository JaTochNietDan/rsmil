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
    pub unresolved: bool,
    pub first: Tick,
    pub limit: Tick,
}

pub struct Destination {
    // Timed signage cues to begin="indefinite" are repeated activations.
    pub activation_only: bool,
    pub first: Option<Tick>,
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
    pub history: SeekHistory,
    // Reconstructing a timeline can enter the same onLoad link again.
    followed: HashSet<Input>,
}

// Only retain the latest interval per authored item. A later iteration
// has a different anchor, so it cannot inherit an earlier EOF.
#[derive(Clone, Default)]
pub struct SeekHistory {
    ends: HashMap<NodeId, (Tick, Tick)>,
    pub interrupted: Option<NodeId>,
    pub rebuilding: bool,
    pub landing: Option<Landing>,
    pub starts: HashMap<NodeId, SavedStarts>,
}

// Bound storage to one parent iteration per child, even on looping signage.
#[derive(Clone)]
pub struct SavedStarts {
    pub parent: Tick,
    pub first: Tick,
    pub latest: Tick,
    pub ended: Option<Tick>,
    pub pending: Vec<Tick>,
}

// Restore the destination instance when reconstructing a presentation.
// Input events that created it must not be replayed into unrelated tracks.
#[derive(Clone, Copy)]
pub struct Landing {
    pub node: NodeId,
    pub slot: usize,
    pub first: Tick,
    pub at: Tick,
}

impl SeekHistory {
    pub fn record(&mut self, node: NodeId, anchor: Tick, end: Tick) {
        self.ends.insert(node, (anchor, end));
    }

    pub fn end(&self, node: NodeId, anchor: Tick) -> Option<Tick> {
        self.ends
            .get(&node)
            .filter(|(at, _)| *at == anchor)
            .map(|(_, end)| *end)
    }

    // The compiled path includes known spans. Add only unresolved
    // siblings, resolving them in sequence order without opening media.
    pub fn resolve(
        &mut self,
        siblings: &[crate::playlist::Item],
        playing: Option<usize>,
        start: Tick,
        limit: Tick,
        now: Tick,
    ) -> Tick {
        let mut cursor = start;
        let mut delta: Tick = 0;
        for (index, item) in siblings.iter().enumerate() {
            if let Some(span) = item.fixed_end() {
                cursor = cursor.saturating_add(span);
                continue;
            }
            let anchor = item.begin.resolve(cursor);
            let end = self.end(item.node, anchor).unwrap_or_else(|| {
                let at = if playing == Some(index) {
                    self.interrupted = Some(item.node);
                    now
                } else {
                    anchor
                };
                let end = at.max(anchor.saturating_add(item.min)).min(limit);
                self.record(item.node, anchor, end);
                end
            });
            delta = delta.saturating_add(end.saturating_sub(cursor));
            cursor = end;
        }
        delta
    }

    pub fn rewind(&mut self, target: Tick) {
        self.ends.retain(|_, (_, end)| *end <= target);
        for saved in self.starts.values_mut() {
            saved.ended = saved.ended.filter(|&at| at <= target);
        }
        self.rebuilding = true;
    }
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
            history: SeekHistory::default(),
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

    pub fn seek(&mut self, input: Input, automatic: bool) -> Option<Arc<Destination>> {
        let destination = self.plan.seeks.get(&input)?;
        if automatic {
            if destination.activation_only || !self.followed.insert(input) {
                return None;
            }
        } else {
            self.followed.clear();
        }
        Some(Arc::clone(destination))
    }
    pub fn settled(&mut self) {
        self.history.rebuilding = false;
        self.history.landing = None;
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
