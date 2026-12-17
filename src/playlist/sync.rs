//! Resolve references outside a sibling group after switch selection. Project
//! deterministic boundaries into the target parent's clock. Dynamic boundaries
//! and actual events are delivered only to live containers at runtime.
use super::{EndSync, Item, Kind, Time};
use crate::timing::{Event, Input, Point, Tick};
use anyhow::{Result, ensure};
use roxmltree::NodeId;
use std::collections::{HashMap, HashSet};

#[derive(Default)]
pub struct Publish {
    pub begin: bool,
    pub end: bool,
    pub forecast: Vec<Tick>,
    pub begin_event: bool,
    pub end_event: bool,
    pub repeat: bool,
}

// A repeating or unscheduled container has an independent simple timeline.
// Only compare positions expressed in the same timeline.
#[derive(Clone, Copy)]
struct Clock {
    scope: NodeId,
    base: Option<Tick>,
    begin: Option<Tick>,
    end: Option<Tick>,
    child_scope: NodeId,
    origin: Option<Tick>,
}

#[derive(Default)]
struct Index {
    clocks: HashMap<NodeId, Clock>,
    edges: HashMap<NodeId, Vec<NodeId>>,
    incoming: HashMap<NodeId, usize>,
    publish: HashMap<NodeId, Publish>,
}

impl Index {
    fn visit(
        &mut self,
        item: &Item,
        siblings: &[Item],
        scope: NodeId,
        base: Option<Tick>,
        limit: Tick,
    ) -> Option<Tick> {
        self.incoming.entry(item.node).or_default();
        for (_, time) in item.times() {
            let source = match time {
                Time::Input(Input::Boundary(id, _), _) => id,
                Time::Sync { sibling, .. } => siblings[sibling].node,
                _ => continue,
            };
            self.edges.entry(source).or_default().push(item.node);
            *self.incoming.entry(item.node).or_default() += 1;
        }
        // Link intervals observe their sources but never constrain the
        // duration or start of the containing media.
        for plan in item.event_links.iter().chain(
            item.sequence_link
                .as_ref()
                .and_then(|link| link.events.as_deref()),
        ) {
            for &(trigger, _, _) in &plan.triggers {
                if let Input::Boundary(source, _) = trigger {
                    self.edges.entry(source).or_default();
                }
            }
        }
        let mut begin = None;
        let mut end = None;
        if item.guard.is_none()
            && let Some(base) = base
            && let Time::Offset(delay) = item.begin
            && item.extra_times.is_empty()
        {
            let start = base.saturating_add(delay);
            if start < limit {
                begin = Some(start);
                if matches!(item.end, None | Some(Time::Offset(_))) {
                    end = crate::player::Active::scheduled_end(item, base, limit);
                }
            }
        }
        // The current child can be clipped before its authored duration
        // by another branch or an event ending the container. Outside
        // listeners then need the runtime boundary, even for fixed media.
        let may_cut_short = matches!(item.end_sync, EndSync::First | EndSync::Child(_))
            && item.dur.is_none()
            && item.end.is_none()
            || !matches!(item.end, None | Some(Time::Offset(_)));
        let (child_scope, origin, cutoff) =
            if item.repetitions != Some(1.) || begin.is_none() || may_cut_short {
                (item.node, Some(0), item.dur.unwrap_or(Tick::MAX))
            } else {
                (scope, begin, end.unwrap_or(limit))
            };
        match &item.kind {
            Kind::Seq(items) => {
                let mut cursor = origin;
                for child in items {
                    cursor = self.visit(child, items, child_scope, cursor, cutoff);
                }
                if let Some(start) = begin
                    && item.dur.is_none()
                    && item.end.is_none()
                    && item.repetitions == Some(1.)
                    && item.repeat_dur.is_none()
                    && item.max == Tick::MAX
                {
                    end = cursor.map(|t| t.max(start.saturating_add(item.min)).min(limit));
                }
            }
            Kind::Par(items, _) => {
                let cutoff = origin.map_or(cutoff, |at| item.parallel_limit(items, at, cutoff));
                for child in items {
                    self.visit(child, items, child_scope, origin, cutoff);
                }
            }
            Kind::Choice(items) | Kind::Exclusive(items, _) => {
                for child in items {
                    self.visit(child, items, child_scope, None, cutoff);
                }
            }
            Kind::Priority(schedule) => {
                for class in &schedule.classes {
                    self.visit(&class.sequence, &[], scope, None, Tick::MAX);
                }
            }
            _ => {}
        }
        self.clocks.insert(
            item.node,
            Clock {
                scope,
                base,
                begin,
                end,
                child_scope,
                origin,
            },
        );
        end
    }

    // A traversal may wake a source through other timing dependencies.
    // Include these upstream sources in static and interpolated cycle checks.
    fn link_sources(
        &self,
        doc: &roxmltree::Document,
        sources: &mut HashSet<(NodeId, NodeId)>,
    ) -> Result<()> {
        if sources.is_empty() {
            return Ok(());
        }
        let mut upstream = HashMap::<_, Vec<_>>::new();
        for (&source, targets) in &self.edges {
            for &target in targets {
                upstream.entry(target).or_default().push(source);
            }
        }
        let mut pending: Vec<_> = sources.iter().copied().collect();
        while let Some((link, node)) = pending.pop() {
            for ancestor in doc.get_node(node).unwrap().ancestors() {
                for &source in upstream.get(&ancestor.id()).into_iter().flatten() {
                    if sources.insert((link, source)) {
                        ensure!(
                            sources.len() <= 65536,
                            "too many automatic link dependencies"
                        );
                        pending.push((link, source));
                    }
                }
            }
        }
        Ok(())
    }

    fn validate(&mut self) -> Result<()> {
        ensure!(
            self.edges.keys().all(|id| self.clocks.contains_key(id)),
            "inactive syncbase source"
        );
        let mut ready: Vec<_> = self
            .incoming
            .iter()
            .filter_map(|(&id, &n)| (n == 0).then_some(id))
            .collect();
        let mut count = 0;
        while let Some(id) = ready.pop() {
            count += 1;
            for target in self.edges.remove(&id).unwrap_or_default() {
                let n = self.incoming.get_mut(&target).unwrap();
                *n -= 1;
                if *n == 0 {
                    ready.push(target);
                }
            }
        }
        ensure!(
            count == self.incoming.len(),
            "cyclic cross-container timing references"
        );
        Ok(())
    }

    fn resolve(&mut self, item: &mut Item) {
        let target = self.clocks[&item.node];
        for time in std::iter::once(&mut item.begin)
            .chain(item.end.iter_mut())
            .chain(item.extra_times.iter_mut().map(|(_, t)| t))
        {
            self.resolve_time(time, target.scope, target.base);
        }
        for plan in &mut item.event_links {
            self.resolve_link(plan, target.child_scope, target.origin);
        }
        if let Some(plan) = item
            .sequence_link
            .as_mut()
            .and_then(|link| link.events.as_deref_mut())
        {
            // A sequence wrapper starts at its preceding sibling's end,
            // before any delay belonging to the first linked child.
            self.resolve_link(plan, target.scope, target.base);
        }
        children(item, |child| self.resolve(child));
    }

    fn resolve_link(
        &mut self,
        plan: &mut crate::area::events::Plan,
        scope: NodeId,
        base: Option<Tick>,
    ) {
        plan.triggers.retain_mut(|(input, end, offset)| {
            let mut time = Time::Input(*input, *offset);
            self.resolve_time(&mut time, scope, base);
            match time {
                Time::Offset(at) => {
                    plan.fixed.push((*end, at));
                    false
                }
                Time::Input(event, _) => {
                    *input = event;
                    true
                }
                _ => unreachable!(),
            }
        });
    }

    fn resolve_time(&mut self, time: &mut Time, scope: NodeId, base: Option<Tick>) {
        let Time::Input(Input::Boundary(source, point), offset) = *time else {
            return;
        };
        let clock = self.clocks[&source];
        let boundary = match point {
            Point::Begin => clock.begin,
            Point::End => clock.end,
            _ => None,
        };
        if clock.scope == scope
            && let Some((at, base)) = boundary.zip(base)
        {
            *time = Time::Offset(at.saturating_sub(base).saturating_add(offset));
            return;
        }
        let publish = self.publish.entry(source).or_default();
        match point {
            Point::Begin => publish.begin = true,
            Point::End if offset < 0 => {
                *time = Time::Input(Input::Forecast(source, offset), offset);
                publish.forecast.push(offset);
            }
            Point::End => publish.end = true,
            Point::Event(Event::Begin) => publish.begin_event = true,
            Point::Event(Event::End) => publish.end_event = true,
            Point::Event(Event::Repeat(_)) => publish.repeat = true,
        }
    }
}

fn children(item: &mut Item, mut visit: impl FnMut(&mut Item)) {
    match &mut item.kind {
        Kind::Choice(items)
        | Kind::Seq(items)
        | Kind::Par(items, _)
        | Kind::Exclusive(items, _) => {
            for child in items {
                visit(child);
            }
        }
        Kind::Priority(schedule) => {
            for class in &mut schedule.classes {
                visit(&mut class.sequence);
            }
        }
        _ => {}
    }
}

fn attach(item: &mut Item, publish: &mut HashMap<NodeId, Publish>) {
    item.publish = publish.remove(&item.node).map(|mut plan| {
        plan.forecast.sort_unstable();
        plan.forecast.dedup();
        Box::new(plan)
    });
    children(item, |child| attach(child, publish));
}

pub(super) fn bind(
    root: &mut Item,
    doc: &roxmltree::Document,
    sources: &mut HashSet<(NodeId, NodeId)>,
) -> Result<()> {
    let mut index = Index::default();
    index.visit(root, &[], root.node, Some(0), Tick::MAX);
    index.link_sources(doc, sources)?;
    index.validate()?;
    index.resolve(root);
    attach(root, &mut index.publish);
    Ok(())
}
