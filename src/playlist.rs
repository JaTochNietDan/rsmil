mod animation;
mod interpolation;
mod resources;
mod sync;
use crate::layout::{Layout, Region};
use crate::timing::{DurationSpec, Tick, Time};
use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, Utc};
use roxmltree::{Document, Node};
use std::collections::{HashMap, VecDeque};
use url::Url;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fill {
    Remove,
    Freeze,
    Hold,
    Transition,
}

fn fill_behavior(n: Node) -> Result<Fill> {
    let inherited = n
        .ancestors()
        .filter_map(|a| a.attribute("fillDefault"))
        .find(|v| *v != "inherit")
        .unwrap_or("auto");
    let value = n
        .attribute("fill")
        .filter(|v| *v != "default")
        .unwrap_or(inherited);
    let value = if value == "transition"
        && !matches!(
            n.tag_name().name(),
            "video" | "img" | "ref" | "text" | "textstream" | "smilText" | "brush"
        ) {
        "auto"
    } else {
        value
    };
    Ok(match value {
        "transition" => Fill::Transition,
        "freeze" => Fill::Freeze,
        "hold" => Fill::Hold,
        "remove" => Fill::Remove,
        "auto"
            if ["dur", "end", "repeatCount", "repeatDur"]
                .iter()
                .any(|a| n.has_attribute(*a)) =>
        {
            Fill::Remove
        }
        "auto" => Fill::Freeze,
        _ => bail!("unsupported fill behavior {value}"),
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EndSync {
    #[default]
    Last,
    All,
    First,
    Child(usize),
}

fn end_sync(n: Node, selected: &[Node]) -> Result<EndSync> {
    let Some(value) = n.attribute("endsync") else {
        return Ok(EndSync::Last);
    };
    ensure!(
        matches!(n.tag_name().name(), "par" | "excl"),
        "endsync requires par or excl"
    );
    match value {
        "last" => Ok(EndSync::Last),
        "all" => Ok(EndSync::All),
        "first" => Ok(EndSync::First),
        _ => {
            let id = value
                .strip_prefix("id(")
                .and_then(|s| s.strip_suffix(')'))
                .unwrap_or(value);
            let index = selected
                .iter()
                .position(|c| {
                    c.attribute("id")
                        .or_else(|| c.attribute(("http://www.w3.org/XML/1998/namespace", "id")))
                        == Some(id)
                })
                .with_context(|| format!("endsync references unknown child {id}"))?;
            Ok(EndSync::Child(index))
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Restart {
    Always,
    WhenNotActive,
    Never,
}

pub(crate) fn restart(n: Node) -> Result<Restart> {
    let parse = |value: &str| {
        Ok(match value {
            "always" => Restart::Always,
            "never" => Restart::Never,
            "whenNotActive" => Restart::WhenNotActive,
            _ => bail!("invalid restart behavior {value}"),
        })
    };
    let inherited = n
        .ancestors()
        .filter_map(|node| node.attribute("restartDefault"))
        .find(|v| *v != "inherit")
        .unwrap_or("always");
    let default = parse(inherited)?;
    match n.attribute("restart") {
        None | Some("default") => Ok(default),
        Some(v) => parse(v),
    }
}

pub struct Cue {
    pub node: roxmltree::NodeId,
    pub window: crate::area::Window,
    pub wrapper: bool,
}

// Only the first selected child carries the wrapper's sequence syncbase.
// The sequence owns its clock, including during gaps and child repeats.
pub struct SequenceLink {
    pub events: Option<Box<crate::area::events::Plan>>,
    pub node: roxmltree::NodeId,
    pub windows: crate::area::Windows,
}

pub struct Item {
    pub templates: Option<Box<interpolation::Attributes>>,
    pub initial: Option<Box<crate::state::Model>>,
    pub guard: Option<Box<crate::state::Expression>>,
    pub publish: Option<Box<sync::Publish>>,
    pub cues: Box<[Cue]>,
    pub event_links: Box<[crate::area::events::Plan]>,
    pub link_clock: bool,
    pub sequence_link: Option<Box<SequenceLink>>,
    pub node: roxmltree::NodeId,
    pub restart: Restart,
    pub fill: Fill,
    pub end_sync: EndSync,
    pub min: Tick,
    pub max: Tick,
    pub refresh_seconds: Option<u32>,
    pub begin: Time,
    pub end: Option<Time>,
    extra_times: Box<[(bool, Time)]>,
    pub dur: Option<Tick>,
    pub legacy_repeat: bool,
    pub repetitions: Option<f64>, // None means indefinite.
    pub repeat_dur: Option<Tick>,
    pub kind: Kind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum MediaType {
    Audio,
    Video,
    Image,
    Text,
}

#[derive(Clone)]
pub enum Inline {
    Text(std::sync::Arc<crate::smil_text::Text>),
    Brush(eframe::egui::Color32),
}

pub enum Kind {
    Edit(Box<crate::state::Edit>),
    Choice(Vec<Item>),
    Prefetch(Url),
    Seq(Vec<Item>),
    Par(Vec<Item>, Vec<usize>),
    Priority(crate::priority::Schedule),
    Exclusive(Vec<Item>, Vec<crate::player::exclusive::Policy>),
    Inline {
        content: Inline,
        region: Region,
        effects: crate::transition::Effects,
    },
    Media {
        src: Url,
        clip: crate::timing::Clip,
        media_type: MediaType,
        text: Option<std::sync::Arc<crate::smil_text::External>>,
        sound: Option<std::sync::Arc<crate::layout::Sound>>,
        region: Region,
        effects: crate::transition::Effects,
    },
}

pub(crate) fn attributes(node: Node, allowed: &[&str]) -> Result<()> {
    for a in node.attributes() {
        if a.namespace().is_none()
            && a.name() == "expr"
            && (allowed.contains(&"dur") || node.has_tag_name("switch"))
        {
            continue;
        }
        if a.namespace() == Some(resources::XML_BASE.0) && matches!(a.name(), "base" | "lang")
            || a.namespace().is_none()
                && matches!(
                    a.name(),
                    "title"
                        | "alt"
                        | "longdesc"
                        | "label"
                        | "class"
                        | "author"
                        | "abstract"
                        | "copyright"
                )
        {
            continue;
        }
        if a.namespace().is_none()
            && crate::content::test_attribute(a.name())
            && matches!(
                node.tag_name().name(),
                "switch"
                    | "a"
                    | "seq"
                    | "par"
                    | "excl"
                    | "priorityClass"
                    | "audio"
                    | "video"
                    | "img"
                    | "ref"
                    | "text"
                    | "textstream"
                    | "brush"
                    | "prefetch"
            )
        {
            continue;
        }
        if matches!(node.tag_name().name(), "text" | "textstream" | "ref")
            && a.namespace().is_none()
            && a.name().starts_with("text")
        {
            continue;
        }
        if matches!(
            a.name(),
            "min" | "max" | "fill" | "fillDefault" | "restart" | "restartDefault"
        ) && a.namespace().is_none()
            && allowed.contains(&"dur")
        {
            if a.name() == "fillDefault" {
                ensure!(
                    matches!(
                        a.value(),
                        "remove" | "freeze" | "hold" | "auto" | "inherit" | "transition"
                    ),
                    "invalid fillDefault"
                );
            }
            continue;
        }
        if a.name() == "id"
            && matches!(
                a.namespace(),
                None | Some("http://www.w3.org/XML/1998/namespace")
            )
        {
            continue;
        }
        ensure!(
            a.namespace().is_none() && allowed.contains(&a.name()),
            "unsupported attribute '{}' on <{}>",
            a.name(),
            node.tag_name().name()
        );
    }
    ensure!(
        node.children()
            .filter(|n| n.is_text())
            .filter_map(|n| n.text())
            .all(|t| t.trim().is_empty()),
        "unexpected text in <{}>",
        node.tag_name().name()
    );
    Ok(())
}

pub fn parse(xml: &str, base: &Url, epoch: DateTime<Utc>) -> Result<Item> {
    Ok(parse_scene(xml, base, epoch)?.0)
}

pub fn parse_scene(
    xml: &str,
    base: &Url,
    epoch: DateTime<Utc>,
) -> Result<(Item, crate::layout::Scene)> {
    parse_with_state(xml, base, epoch, |_| {
        bail!("external state requires a source loader")
    })
}

pub fn parse_with_state(
    xml: &str,
    base: &Url,
    epoch: DateTime<Utc>,
    mut load: impl FnMut(&Url) -> Result<Option<std::sync::Arc<str>>>,
) -> Result<(Item, crate::layout::Scene)> {
    let doc = Document::parse_with_options(
        xml,
        roxmltree::ParsingOptions {
            nodes_limit: 100_000,
            ..Default::default()
        },
    )?;
    let root = doc.root_element();
    ensure!(
        root.tag_name().name() == "smil"
            && matches!(
                root.tag_name().namespace(),
                None | Some("http://www.w3.org/ns/SMIL")
                    | Some("http://www.w3.org/2001/SMIL20/Language")
            ),
        "expected SMIL document"
    );
    attributes(root, &["version", "baseProfile"])?;
    ensure!(
        root.attribute("version")
            .is_none_or(|v| matches!(v, "3.0" | "2.1" | "2.0" | "1.0")),
        "unsupported SMIL version"
    );
    // The declared profile is metadata. The individual elements and
    // attributes still pass through the normal feature checks.
    let mut body = None;
    let (info, refresh_seconds) = crate::metadata::Info::read(root)?;
    let mut saw_head = false;
    let mut layout = None;
    let mut styles = crate::smil_text::Styles::default();
    let mut transitions = crate::transition::Classes::default();
    let mut tests = crate::content::Tests::device();
    let mut schema = crate::state::Schema::default();
    let mut resources = resources::Resources::new(base);
    let mut allow_file = base.scheme() == "file";
    let mut initial = None;
    for n in root.children().filter(crate::metadata::element) {
        ensure!(
            n.tag_name().namespace() == root.tag_name().namespace(),
            "unexpected namespace"
        );
        match n.tag_name().name() {
            "head" if !saw_head && body.is_none() => {
                saw_head = true;
                attributes(n, &[])?;
                // A layout may refer to a custom test declared later in the head.
                let mut layout_source = None;
                for meta in n.children().filter(crate::metadata::element) {
                    ensure!(
                        meta.tag_name().namespace() == root.tag_name().namespace(),
                        "unexpected head namespace"
                    );
                    if meta.has_tag_name("state") {
                        ensure!(initial.is_none(), "duplicate state");
                        let data = if meta.has_attribute("src") {
                            let url = resources.media_url(meta).context("invalid state source")?;
                            ensure!(
                                url.fragment().is_none(),
                                "state source fragments are unsupported"
                            );
                            allow_file &= url.scheme() == "file";
                            load(&url)?
                        } else {
                            None
                        };
                        initial = Some(Box::new(schema.read(meta, data.as_deref())?));
                        continue;
                    }
                    if meta.tag_name().name() == "customAttributes" {
                        tests.declare(meta)?;
                        continue;
                    }
                    if meta.tag_name().name() == "textStyling" {
                        styles.read(meta)?;
                        continue;
                    }
                    if meta.tag_name().name() == "transition" {
                        transitions.declare(meta)?;
                        continue;
                    }
                    if matches!(meta.tag_name().name(), "layout" | "switch") {
                        ensure!(layout_source.replace(meta).is_none(), "duplicate layout");
                        continue;
                    }
                    bail!("unsupported head element <{}>", meta.tag_name().name());
                }
                if let Some(source) = layout_source
                    && let Some(selected) = tests.layout(source)?
                {
                    layout = Some(Layout::parse(selected)?);
                    styles.regions(selected);
                }
            }
            "body" if body.is_none() => body = Some(n),
            name => bail!("unsupported or duplicate <{name}>"),
        }
    }
    let body = body.context("missing body")?;
    let mut media_ids = HashMap::new();
    let mut timed = HashMap::new();
    let mut needs_state = false;
    for n in crate::metadata::elements(body) {
        needs_state |= n
            .attributes()
            .any(|a| crate::state::template::dynamic(a.value()))
            || n.has_attribute("expr")
            || matches!(n.tag_name().name(), "setvalue" | "delvalue" | "newvalue");
        if let Some(id) = n
            .attribute("id")
            .or_else(|| n.attribute(("http://www.w3.org/XML/1998/namespace", "id")))
        {
            let name = n.tag_name().name();
            let media = matches!(
                name,
                "img" | "video" | "audio" | "ref" | "text" | "textstream" | "smilText" | "brush"
            );
            if media || matches!(name, "a" | "area" | "anchor") {
                media_ids
                    .entry(id)
                    .and_modify(|v| *v = None)
                    .or_insert(Some(n.id()));
            }
            if media
                || (is_animation(n) && n.parent_element().is_some_and(|p| p.has_tag_name("par")))
                || matches!(
                    name,
                    "par"
                        | "seq"
                        | "excl"
                        | "prefetch"
                        | "body"
                        | "setvalue"
                        | "newvalue"
                        | "delvalue"
                )
            {
                timed
                    .entry(id)
                    .and_modify(|v| *v = None)
                    .or_insert(Some(n.id()));
            }
        }
    }
    let mut context = ParseContext {
        cued: Default::default(),
        link_sources: Default::default(),
        scheduled_links: Default::default(),
        media_ids,
        timed,
        cross: false,
        allow_file,
        schema,
        resources,
        epoch,
        layout: layout.unwrap_or_default(),
        transitions,
        styles,
        tests,
    };
    let mut root = item(body, &mut context, false, 0)?;
    root.refresh_seconds = refresh_seconds;
    if needs_state && initial.is_none() {
        initial = Some(Box::new(crate::state::Model::empty()));
    }
    if let Some(model) = initial.as_mut() {
        model.device = Some(std::sync::Arc::new(context.tests));
        model.watches = std::mem::take(&mut context.schema.watches);
    }
    root.initial = initial;
    context.layout.scene.info = info;
    let mut links = HashMap::new();
    let mut bound = std::collections::HashSet::new();
    for area in context.layout.scene.areas.values().flatten() {
        // Several visual children can share one wrapper and activation.
        if !bound.insert(area.node) {
            continue;
        }
        let node = doc.get_node(area.node).context("unknown link")?;
        if let Some(label) = ["title", "alt"]
            .iter()
            .filter_map(|&attr| node.attribute(attr))
            .map(str::trim)
            .find(|label| !label.is_empty())
        {
            context
                .layout
                .scene
                .link_labels
                .insert(area.node, label.chars().take(128).collect());
        }
        if let Some(id) = crate::area::destination(node)? {
            links
                .entry(id)
                .or_insert_with(Vec::new)
                .push(crate::timing::Input::Activate(area.node));
        }
    }
    let mut plan = crate::state::links::Plan::default();
    for &node in context.cued.keys() {
        let link = doc.get_node(node).context("unknown cued link")?;
        if let Some(id) = crate::area::destination(link)? {
            links
                .entry(id)
                .or_default()
                .push(crate::timing::Input::Traverse(node));
        } else {
            plan.add(link, &context.schema)?;
        }
    }
    if !links.is_empty() || plan.has_templates() {
        let mut seen = std::collections::HashSet::new();
        for n in crate::metadata::elements(body) {
            if let Some(id) = n
                .attribute("id")
                .or_else(|| n.attribute(("http://www.w3.org/XML/1998/namespace", "id")))
                && (plan.has_templates() || links.contains_key(id))
            {
                ensure!(seen.insert(id), "ambiguous local link target {id}");
            }
        }
        root.bind_links(&doc, &mut links, &mut plan, false, Some(0), &mut Vec::new())?;
        ensure!(links.is_empty(), "missing or inactive link target");
    }
    if context.cross {
        sync::bind(&mut root, &doc, &mut context.link_sources)?;
    }
    if !context.cued.is_empty() {
        context
            .link_sources
            .extend(context.cued.iter().map(|(&link, &source)| (link, source)));
        check_traversals(&doc, &context.link_sources)?;
    }
    if plan.has_templates() || !plan.seeks.is_empty() {
        let model = root
            .initial
            .get_or_insert_with(|| Box::new(crate::state::Model::empty()));
        model.links = Some(plan.finish(&doc, &context.link_sources)?);
    }
    Ok((root, context.layout.scene))
}

// Reject cycles between automatic sources and their containing destinations.
// Use an iterative sort so long chains don't consume the call stack.
fn check_traversals(
    doc: &Document,
    sources: &std::collections::HashSet<(roxmltree::NodeId, roxmltree::NodeId)>,
) -> Result<()> {
    let mut incoming = HashMap::new();
    let mut edges = HashMap::<_, Vec<_>>::new();
    for &(link, source) in sources {
        let Some(target) = crate::area::destination(doc.get_node(link).unwrap())? else {
            continue;
        };
        incoming.entry(target).or_insert(0usize);
        for parent in doc.get_node(source).unwrap().ancestors() {
            if let Some(id) = parent
                .attribute("id")
                .or_else(|| parent.attribute(("http://www.w3.org/XML/1998/namespace", "id")))
            {
                edges.entry(id).or_default().push(target);
                *incoming.entry(target).or_default() += 1;
                incoming.entry(id).or_default();
            }
        }
    }
    let mut ready: Vec<_> = incoming
        .iter()
        .filter_map(|(&id, &count)| (count == 0).then_some(id))
        .collect();
    while let Some(id) = ready.pop() {
        for &target in edges.get(id).into_iter().flatten() {
            let count = incoming.get_mut(target).unwrap();
            *count -= 1;
            if *count == 0 {
                ready.push(target);
            }
        }
    }
    ensure!(
        incoming.values().all(|&count| count == 0),
        "cyclic automatic links"
    );
    Ok(())
}

struct ParseContext<'a, 'doc, 'input> {
    scheduled_links: std::collections::HashSet<roxmltree::NodeId>,
    link_sources: std::collections::HashSet<(roxmltree::NodeId, roxmltree::NodeId)>,
    cued: HashMap<roxmltree::NodeId, roxmltree::NodeId>,
    styles: crate::smil_text::Styles<'doc, 'input>,
    cross: bool,
    allow_file: bool,
    schema: crate::state::Schema,
    timed: HashMap<&'doc str, Option<roxmltree::NodeId>>,
    media_ids: HashMap<&'doc str, Option<roxmltree::NodeId>>,
    resources: resources::Resources<'a>,
    epoch: DateTime<Utc>,
    layout: Layout,
    transitions: crate::transition::Classes,
    tests: crate::content::Tests,
}

impl ParseContext<'_, '_, '_> {
    fn effects(&self, n: Node) -> crate::transition::Effects {
        let mut effects = self.transitions.resolve(n);
        effects.inline_enter = self.layout.scene.entrance(n);
        effects
    }
}

fn priority_schedule(n: Node, context: &mut ParseContext, depth: usize) -> Result<Kind> {
    use crate::priority::{Class, Schedule, Window};
    let mut classes = Vec::new();
    let mut fallback = false;
    for class in context.tests.children(n)? {
        ensure!(
            class.has_tag_name("priorityClass") && !fallback,
            "expected ordered priority classes with fallback last"
        );
        attributes(class, &["higher", "lower", "peers"])?;
        for (key, value) in [("higher", "stop"), ("lower", "defer"), ("peers", "stop")] {
            ensure!(
                class.attribute(key).is_none_or(|v| v == value),
                "unsupported priority policy {key}"
            );
        }
        let sequences: Vec<_> = class.children().filter(crate::metadata::element).collect();
        let [seq] = sequences.as_slice() else {
            bail!("expected one sequence per priority class")
        };
        attributes(*seq, &["begin", "end", "repeatCount", "repeat"])?;
        ensure!(
            seq.has_tag_name("seq")
                && seq
                    .attribute("repeatCount")
                    .or_else(|| seq.attribute("repeat"))
                    == Some("indefinite"),
            "expected a looping priority sequence"
        );
        let window = match (seq.attribute("begin"), seq.attribute("end")) {
            (None, None) => {
                fallback = true;
                None
            }
            (Some(begin), Some(end)) => Some(Window::parse(begin, end)?),
            _ => bail!("expected both begin and end for a daily window"),
        };
        let mut children = Vec::new();
        for child in context.tests.children(*seq)? {
            ensure!(
                child.tag_name().namespace() == n.tag_name().namespace(),
                "unexpected priority child namespace"
            );
            children.push(item(child, context, true, depth + 3)?);
        }
        ensure!(!children.is_empty(), "empty looping priority sequence");
        let mut sequence = Item {
            kind: Kind::Seq(children),
            ..Item::group(seq.id())
        };
        if let Some(period) = sequence.fixed_cycle() {
            sequence.dur = Some(period);
            sequence.repetitions = None;
        }
        classes.push(Class { window, sequence });
    }
    ensure!(!classes.is_empty(), "empty exclusive schedule");
    Ok(Kind::Priority(Schedule {
        epoch: context.epoch,
        classes,
    }))
}

// Compute a dependency order once. Keep the actual children in document
// order for simultaneous starts, endsync IDs, and lookahead.
fn sync_order(items: &[Item]) -> Result<Vec<usize>> {
    if !items.iter().any(|i| {
        !i.extra_times.is_empty()
            || matches!(
                i.begin,
                Time::Sync { .. } | Time::Indefinite | Time::Input(..) | Time::Document { .. }
            )
            || matches!(
                i.end,
                Some(Time::Sync { .. } | Time::Input(..) | Time::Document { .. })
            )
    }) {
        return Ok(Vec::new());
    }
    let mut dependents = vec![Vec::new(); items.len()];
    let mut remaining = vec![0; items.len()];
    let mut ready = VecDeque::new();
    for (i, item) in items.iter().enumerate() {
        for (_, time) in item.times() {
            if let Time::Sync { sibling, .. } = time {
                dependents[sibling].push(i);
                remaining[i] += 1;
            }
        }
        if remaining[i] == 0 {
            ready.push_back(i);
        }
    }
    let mut order = Vec::with_capacity(items.len());
    while let Some(i) = ready.pop_front() {
        order.push(i);
        for &next in &dependents[i] {
            remaining[next] -= 1;
            if remaining[next] == 0 {
                ready.push_back(next);
            }
        }
    }
    ensure!(
        order.len() == items.len(),
        "cyclic syncbase references in par"
    );
    Ok(order)
}

fn is_animation(n: Node) -> bool {
    matches!(
        n.tag_name().name(),
        "animate" | "set" | "animateColor" | "animateMotion" | "transitionFilter"
    )
}

fn interval(
    n: Node,
    context: &mut ParseContext,
    sequential: bool,
    siblings: Option<&HashMap<&str, usize>>,
) -> Result<Item> {
    // A link selected at runtime needs one guarded branch. Its begin,
    // duration and repeats affect only link activity, never child media.
    if n.has_tag_name("a") {
        crate::area::validate_link(n)?;
        return Ok(Item {
            guard: context.schema.guard(n),
            fill: Fill::Freeze,
            ..Item::group(n.id())
        });
    }
    let epoch = context.epoch;
    let name = n.tag_name().name();
    let mut extra_times = Vec::new();
    let mut timing = |key: &str| -> Result<Option<Time>> {
        let Some(value) = n.attribute(key) else {
            return Ok(None);
        };
        let mut first = None;
        for s in crate::timing::values(value) {
            let time = if let Some(change) = context.schema.change(s)? {
                change
            } else {
                Time::scoped(
                    s,
                    epoch,
                    siblings,
                    n.id(),
                    &context.timed,
                    &context.media_ids,
                )
                .with_context(|| format!("<{name}> {key}={s:?}"))?
            };
            context.cross |= matches!(time, Time::Input(crate::timing::Input::Boundary(..), _));
            ensure!(
                key == "end" || siblings.is_some() || !matches!(time, Time::Input(..)),
                "input-based starts require par or excl"
            );
            if first.is_none() {
                first = Some(time);
            } else {
                ensure!(
                    key == "end" || siblings.is_some(),
                    "multiple begin times require par or excl"
                );
                extra_times.push((key == "end", time));
            }
        }
        Ok(first)
    };
    let begin = timing("begin")?.unwrap_or(Time::Offset(0));
    ensure!(
        !sequential || matches!(begin, Time::Offset(v) if v>=0),
        "a seq child needs a nonnegative offset begin; use par for wallclock begins"
    );
    let end = timing("end")?;
    let DurationSpec {
        mut dur,
        min,
        max,
        repeat_dur,
        repetitions,
    } = DurationSpec::parse(n)?;
    let legacy = crate::timing::legacy_repeat(n)?;
    let repetitions = legacy.unwrap_or(repetitions);
    if is_animation(n) && dur.is_none() {
        dur = Some(match name {
            "set" => Tick::MAX,
            "transitionFilter" => 1000,
            _ => bail!("animation requires dur"),
        });
    }
    Ok(Item {
        guard: context.schema.guard(n),
        restart: restart(n)?,
        min,
        max,
        fill: fill_behavior(n)?,
        begin,
        end,
        extra_times: extra_times.into_boxed_slice(),
        dur,
        legacy_repeat: legacy.is_some(),
        repetitions,
        repeat_dur,
        ..Item::group(n.id())
    })
}

fn item(n: Node, context: &mut ParseContext, sequential: bool, depth: usize) -> Result<Item> {
    let mut timing = interval(n, context, sequential, None)?;
    populate(n, context, depth, &mut timing, vec![])?;
    Ok(timing)
}

// A statically selected switch disappears from the schedule. A switch
// with state-dependent branches remains an item and owns the wrapper.
fn direct_link<'a, 'i>(n: Node<'a, 'i>) -> Option<Node<'a, 'i>> {
    crate::content::timing_parent(n).filter(|a| a.has_tag_name("a"))
}

fn link_time(link: Node, context: &mut ParseContext, v: &str) -> Result<Time> {
    if let Some(change) = context.schema.change(v)? {
        return Ok(change);
    }
    Time::scoped(
        v,
        context.epoch,
        Some(&HashMap::new()),
        link.id(),
        &context.timed,
        &context.media_ids,
    )
}

fn event_plan(link: Node, context: &mut ParseContext) -> Result<crate::area::events::Plan> {
    let plan = crate::area::events::Plan::parse(link, None, |v| link_time(link, context, v))?;

    for &(input, end, _) in &plan.triggers {
        if let crate::timing::Input::Boundary(id, _) = input {
            context.cross = true;
            if !plan.manual && !end {
                context.link_sources.insert((link.id(), id));
            }
        }
    }
    Ok(plan)
}

fn populate<'a, 'i>(
    n: Node<'a, 'i>,
    context: &mut ParseContext,
    depth: usize,
    timing: &mut Item,
    extra: Vec<crate::layout::Animation<'a, 'i>>,
) -> Result<()> {
    let name = n.tag_name().name();
    ensure!(depth < 64, "timing tree exceeds 64 levels");
    let mut sync = EndSync::Last;
    let mut dur = timing.dur;
    let end = timing.end;
    let media = matches!(
        name,
        "audio" | "video" | "img" | "ref" | "text" | "textstream"
    );
    let animations = if media || matches!(name, "brush" | "smilText") {
        crate::layout::animation_children(n, extra)?
    } else {
        Vec::new()
    };
    let mut templates =
        if (media && n.has_attribute("src")) || matches!(name, "brush" | "smilText" | "prefetch") {
            interpolation::Attributes::parse(n, context)?
        } else {
            None
        };
    let dynamic_url = templates.as_ref().is_some_and(|t| t.source.is_some());
    let mut cues = Vec::new();
    let mut plans = Vec::new();
    let kind = if is_animation(n) {
        ensure!(
            n.parent_element().is_some_and(|p| p.has_tag_name("par")),
            "explicit animation requires a par"
        );
        Kind::Seq(Vec::new())
    } else if matches!(name, "setvalue" | "delvalue" | "newvalue") {
        Kind::Edit(Box::new(context.schema.edit(n)?))
    } else if name == "switch" {
        attributes(n, &["allowReorder"])?;
        let mut choices = Vec::new();
        for branch in context.tests.alternatives(n)? {
            ensure!(
                branch.tag_name().namespace() == n.tag_name().namespace(),
                "unexpected switch namespace"
            );
            choices.push(item(branch, context, false, depth + 1)?);
        }
        Kind::Choice(choices)
    } else if name == "prefetch" {
        attributes(
            n,
            &[
                "src",
                "begin",
                "end",
                "dur",
                "mediaSize",
                "mediaTime",
                "bandwidth",
            ],
        )?;
        ensure!(
            !n.children().any(|c| crate::metadata::element(&c)),
            "unsupported prefetch child"
        );
        // Honor whole-resource hints; partial and bandwidth-limited hints can
        // be declined by the user agent rather than exceeding the requested amount.
        let whole = ["mediaSize", "mediaTime", "bandwidth"].iter().all(|key| {
            n.attribute(*key)
                .is_none_or(|v| matches!(v.trim(), "100%" | "0%"))
        });
        let src = if dynamic_url {
            context.resources.template_base(n)?
        } else {
            context.resources.media_url(n)?
        };
        if whole {
            Kind::Prefetch(src)
        } else {
            templates = None;
            Kind::Seq(Vec::new())
        }
    } else if name == "brush" {
        attributes(
            n,
            &[
                "color",
                "begin",
                "end",
                "dur",
                "repeat",
                "repeatCount",
                "repeatDur",
                "transIn",
                "transOut",
                "region",
                "top",
                "left",
                "width",
                "height",
                "bottom",
                "right",
                "backgroundColor",
                "backgroundOpacity",
                "mediaOpacity",
                "mediaBackgroundOpacity",
                "sensitivity",
                "chromaKey",
                "chromaKeyOpacity",
                "chromaKeyTolerance",
                "z-index",
            ],
        )?;
        ensure!(
            !n.children()
                .any(|c| c.is_text() && !c.text().unwrap_or_default().trim().is_empty()),
            "unexpected text inside brush"
        );
        let color = crate::layout::parse_color(
            n.attribute("color")
                .filter(|v| !crate::state::template::dynamic(v))
                .unwrap_or("transparent"),
        )?
        .unwrap_or(eframe::egui::Color32::TRANSPARENT);
        Kind::Inline {
            content: Inline::Brush(color),
            region: context
                .layout
                .resolve_item(n, None, &animations, &context.timed)?,
            effects: context.effects(n),
        }
    } else if name == "smilText" {
        let region = context
            .layout
            .resolve_item(n, None, &animations, &context.timed)?;
        let mut text = crate::smil_text::Text::parse(n, &context.styles)?;
        if dur.is_none()
            && end.is_none()
            && let Some(attrs) = templates.as_mut()
            && attrs.placement.is_some()
            && text.defer_motion()
        {
            attrs.measure_text = true;
        } else {
            text.set_duration(dur, region.logical_size());
            if dur.is_none() && end.is_none() && text.duration() > 0 {
                dur = Some(text.duration());
            }
        }
        Kind::Inline {
            content: Inline::Text(std::sync::Arc::new(text)),
            region,
            effects: context.effects(n),
        }
    } else if media {
        attributes(
            n,
            &[
                "begin",
                "end",
                "dur",
                "repeat",
                "repeatCount",
                "repeatDur",
                "src",
                "type",
                "clipBegin",
                "clipEnd",
                "clip-begin",
                "clip-end",
                "transIn",
                "transOut",
                "region",
                "top",
                "left",
                "width",
                "height",
                "bottom",
                "right",
                "backgroundColor",
                "backgroundOpacity",
                "mediaOpacity",
                "mediaBackgroundOpacity",
                "sensitivity",
                "chromaKey",
                "chromaKeyOpacity",
                "chromaKeyTolerance",
                "z-index",
                "fit",
                "regPoint",
                "regAlign",
                "mediaAlign",
                "panZoom",
                "soundLevel",
                "soundAlign",
                "popName",
                "popFileName",
                "popTags",
            ],
        )?;
        if n.has_attribute("src") {
            let src = if dynamic_url {
                context.resources.template_base(n)?
            } else {
                context.resources.media_url(n)?
            };
            let media_type = if let Some(t) = templates.as_mut()
                && t.infer
            {
                t.text = Some(crate::smil_text::External::new(
                    n,
                    &context.styles,
                    dur,
                    &src,
                )?);
                MediaType::Video
            } else {
                resources::media_type(n, &src)?
            };
            ensure!(
                !matches!(media_type, MediaType::Audio | MediaType::Text)
                    || !n.has_attribute("panZoom"),
                "panZoom requires video or image media"
            );
            let clip = if templates.as_ref().is_some_and(|t| t.clip.is_some()) {
                ensure!(
                    media_type != MediaType::Image,
                    "clipping a still image is unsupported"
                );
                crate::timing::Clip::default()
            } else {
                crate::timing::Clip::parse(n, media_type == MediaType::Image)?
            };
            let region =
                context
                    .layout
                    .resolve_item(n, Some(media_type), &animations, &context.timed)?;
            let text = if media_type == MediaType::Text {
                Some(std::sync::Arc::new(crate::smil_text::External::new(
                    n,
                    &context.styles,
                    dur,
                    &src,
                )?))
            } else {
                ensure!(
                    templates.as_ref().is_some_and(|t| t.infer)
                        || !n.attributes().any(|a| a.name().starts_with("text")),
                    "text styles require text media"
                );
                None
            };
            let effects = context.effects(n);
            let sound = if matches!(media_type, MediaType::Image | MediaType::Text) {
                ensure!(
                    !n.has_attribute("soundLevel") && !n.has_attribute("soundAlign"),
                    "soundLevel and soundAlign require audio or video"
                );
                None
            } else {
                crate::layout::Sound::parse(n, region, clip.start_ms(), effects, &animations)?
            };
            Kind::Media {
                text,
                src,
                sound,
                clip,
                region,
                effects,
                media_type,
            }
        } else {
            // BasicMedia permits an absent src. Its intrinsic duration is zero,
            // but explicit timing and sibling references still participate.
            ensure!(
                !n.children().any(|c| crate::metadata::element(&c)),
                "unsupported child of source-free media"
            );
            Kind::Seq(Vec::new())
        }
    } else if name == "excl"
        && n.children()
            .filter(|c| c.has_tag_name("priorityClass"))
            .flat_map(|c| c.children().filter(crate::metadata::element))
            .any(|c| {
                c.attribute("begin")
                    .is_some_and(|v| v.starts_with("wallclock(R/"))
            })
    {
        attributes(n, &["begin", "end", "dur"])?;
        priority_schedule(n, context, depth)?
    } else {
        let branch = name == "a";
        let name = if branch {
            // A switch does not change the time container of a link's
            // children. Keep their order, offsets and sibling syncbases.
            n.ancestors()
                .skip(1)
                .map(|a| a.tag_name().name())
                .find(|name| matches!(*name, "seq" | "body" | "par" | "excl"))
                .context("missing link time container")?
        } else {
            ensure!(
                matches!(name, "body" | "seq" | "par" | "excl"),
                "unsupported element <{name}>"
            );
            attributes(
                n,
                &[
                    "begin",
                    "end",
                    "dur",
                    "repeat",
                    "repeatCount",
                    "repeatDur",
                    "endsync",
                ],
            )?;
            name
        };
        let mut selected = context.tests.children(n)?;
        let mut policies = Vec::new();
        let concurrent = matches!(name, "par" | "excl");
        if name == "excl" {
            use crate::player::exclusive::Policy;
            if selected.iter().any(|c| c.has_tag_name("priorityClass")) {
                let mut flattened = Vec::new();
                for (rank, class) in selected.into_iter().enumerate() {
                    ensure!(
                        class.has_tag_name("priorityClass")
                            && class.tag_name().namespace() == n.tag_name().namespace(),
                        "cannot mix priority classes and timed children"
                    );
                    attributes(class, &["higher", "lower", "peers", "pauseDisplay"])?;
                    let policy = Policy::parse(class, rank)?;
                    for child in context.tests.children(class)? {
                        policies.push(policy);
                        flattened.push(child);
                    }
                }
                selected = flattened;
            } else {
                policies.resize(selected.len(), Policy::default());
            }
        }
        sync = end_sync(n, &selected)?;
        let mut ids = HashMap::new();
        if concurrent {
            for (index, c) in selected.iter().enumerate() {
                if let Some(id) = c
                    .attribute("id")
                    .or_else(|| c.attribute(("http://www.w3.org/XML/1998/namespace", "id")))
                {
                    ensure!(
                        !id.is_empty() && ids.insert(id, index).is_none(),
                        "empty or duplicate syncbase id {id}"
                    );
                }
            }
        }
        // Resolve all sibling timing before compiling the media's tracks.
        // The scheduler keeps the same intervals, including pending events.
        let mut children = Vec::with_capacity(selected.len());
        for &c in &selected {
            ensure!(
                c.tag_name().namespace() == n.tag_name().namespace()
                    && c.tag_name().name() != "body",
                "unexpected child of <{name}>"
            );
            let mut child = interval(c, context, !concurrent, concurrent.then_some(&ids))?;
            if name == "excl"
                && !c.has_attribute("begin")
                && !matches!(c.tag_name().name(), "switch" | "a")
            {
                child.begin = Time::Indefinite;
            }
            children.push(child);
        }
        let order = if concurrent {
            sync_order(&children)?
        } else {
            vec![]
        };
        // Exclusive siblings can pause or interrupt each other. Schedule
        // negative offsets on the source clock just like external listeners.
        if name == "excl" {
            for child in &mut children {
                for time in std::iter::once(&mut child.begin)
                    .chain(child.end.iter_mut())
                    .chain(child.extra_times.iter_mut().map(|(_, time)| time))
                {
                    if let Time::Sync {
                        sibling,
                        point: crate::timing::Point::End,
                        offset,
                    } = *time
                        && offset < 0
                    {
                        *time = Time::Input(
                            crate::timing::Input::Boundary(
                                selected[sibling].id(),
                                crate::timing::Point::End,
                            ),
                            offset,
                        );
                        context.cross = true;
                    }
                }
            }
        }
        let mut targeted = if name == "par" && selected.iter().copied().any(is_animation) {
            animation::animation_targets(
                &selected,
                &ids,
                &context.media_ids,
                &children,
                &order,
                dur.unwrap_or(Tick::MAX),
            )?
        } else {
            HashMap::new()
        };
        timing.link_clock = (branch && crate::area::timed(n))
            || concurrent
                && selected
                    .iter()
                    .copied()
                    .filter_map(direct_link)
                    .any(crate::area::timed);
        for (c, child) in selected.into_iter().zip(&mut children) {
            populate(
                c,
                context,
                depth + 1,
                child,
                targeted.remove(&c.id()).unwrap_or_default(),
            )?;
            if concurrent
                && !branch
                && let Some(link) = direct_link(c)
                && crate::area::events::uses(link)
                && context.scheduled_links.insert(link.id())
            {
                let plan = event_plan(link, context)?;
                if plan.cue {
                    context.cued.insert(link.id(), n.id());
                }
                plans.push(plan);
            }
            // Parallel links and explicitly timed exclusive links run on
            // the container clock, independent of individual child starts.
            if concurrent && child.cues.iter().any(|c| c.wrapper) {
                let mut own = Vec::new();
                for mut cue in std::mem::take(&mut child.cues).into_vec() {
                    if cue.wrapper
                        && (name == "par"
                            || crate::area::timed(n.document().get_node(cue.node).unwrap()))
                    {
                        context.cued.insert(cue.node, n.id());
                        cue.wrapper = false;
                        cues.push(cue);
                    } else {
                        own.push(cue);
                    }
                }
                child.cues = own.into_boxed_slice();
            }
        }
        if name == "excl" {
            Kind::Exclusive(children, policies)
        } else if name == "par" {
            Kind::Par(children, order)
        } else {
            Kind::Seq(children)
        }
    };
    if let Some(mut areas) = context.layout.scene.areas.remove(&n.id()) {
        if areas.iter().any(|area| area.event_timed) {
            let mut siblings = crate::area::events::Siblings::new(n);
            for area in &areas {
                let link = n.document().get_node(area.node).unwrap();
                if crate::area::is_area(link) {
                    siblings.add(link, area, |v| link_time(link, context, v))?;
                }
            }
            let local = siblings.finish(&mut context.link_sources)?;
            context.cross |= local
                .iter()
                .flat_map(|p| &p.triggers)
                .any(|(input, _, _)| matches!(input, crate::timing::Input::Boundary(..)));
            plans.extend(local);
        }
        areas.retain(|area| {
            let link = n.document().get_node(area.node).unwrap();
            if !area.automatic && (link.has_tag_name("a") || !crate::area::dynamic(link)) {
                return true;
            }
            context.cued.insert(area.node, n.id());
            cues.extend(area.windows.iter().map(|&window| Cue {
                node: area.node,
                window,
                wrapper: false,
            }));
            !area.automatic
        });
        if !areas.is_empty() {
            context.layout.scene.areas.insert(n.id(), areas);
        }
    }
    // Conditional links own their cues so unselected branches cannot
    // resolve state templates or send automatic navigation events.
    if name == "a" {
        if crate::area::events::uses(n) {
            plans.push(event_plan(n, context)?);
        }
        if n.attribute("actuate") == Some("onLoad") || crate::area::dynamic(n) {
            context.cued.insert(n.id(), n.id());
            cues.extend(crate::area::wrapper_windows(n)?.iter().map(|&window| Cue {
                node: n.id(),
                window,
                wrapper: false,
            }));
        }
    } else if let Some(link) = direct_link(n)
        && !crate::content::conditional_link(link)
    {
        let scheduled = link.attribute("actuate") == Some("onLoad") || crate::area::dynamic(link);
        if let Some(parent) = crate::content::timing_parent(link)
            .filter(|p| p.has_tag_name("seq") || p.has_tag_name("body"))
            && crate::area::timed(link)
        {
            if context.scheduled_links.insert(link.id()) {
                let windows = if scheduled {
                    context.cued.insert(link.id(), parent.id());
                    crate::area::wrapper_windows(link)?
                } else {
                    std::sync::Arc::from([])
                };
                timing.sequence_link = Some(Box::new(SequenceLink {
                    events: if crate::area::events::uses(link) {
                        Some(Box::new(event_plan(link, context)?))
                    } else {
                        None
                    },
                    node: link.id(),
                    windows,
                }));
            }
        } else if scheduled
            && !crate::area::events::uses(link)
            && let std::collections::hash_map::Entry::Vacant(entry) = context.cued.entry(link.id())
        {
            entry.insert(n.id());
            cues.extend(
                crate::area::wrapper_windows(link)?
                    .iter()
                    .map(|&window| Cue {
                        node: link.id(),
                        window,
                        wrapper: true,
                    }),
            );
        }
    }
    cues.sort_by_key(|c| c.window.begin);
    timing.templates = templates;
    timing.cues = cues.into_boxed_slice();
    timing.event_links = plans.into_boxed_slice();
    timing.end_sync = sync;
    timing.dur = dur;
    timing.kind = kind;
    if timing.dur.is_none() && timing.repetitions != Some(1.) && !timing.legacy_repeat {
        timing.dur = timing.fixed_cycle();
    }
    Ok(())
}

impl Item {
    // A deterministic container can join the current iteration directly,
    // even when wallclock() placed its first iteration years in the past.
    // Leave uncertain schedules on the normal event/decoder-driven path.
    fn fixed_cycle(&self) -> Option<Tick> {
        let duration = match &self.kind {
            Kind::Seq(items) => items.iter().try_fold(0_i64, |cursor, child| {
                cursor.checked_add(child.fixed_end()?)
            })?,
            Kind::Par(items, _) => match self.end_sync {
                EndSync::Child(i) => items.get(i)?.fixed_end()?,
                sync => {
                    let first = sync == EndSync::First;
                    items
                        .iter()
                        .try_fold(if first { Tick::MAX } else { 0 }, |bound, child| {
                            let end = child.fixed_end()?;
                            Some(if first {
                                bound.min(end)
                            } else {
                                bound.max(end)
                            })
                        })?
                }
            },
            _ => return None,
        };
        (duration > 0 && duration < Tick::MAX).then_some(duration)
    }

    // In a sequence a hyperlink can resolve an unknown media end. Keep
    // this separate from fixed_end so normal playback still waits for EOF.
    pub(crate) fn unresolved_media(&self) -> bool {
        self.guard.is_none()
            && self.end.is_none()
            && self.extra_times.is_empty()
            && matches!(self.begin, Time::Offset(_))
            && (self.dur == Some(Tick::MAX)
                && matches!(self.kind, Kind::Media { .. } | Kind::Inline { .. })
                || self.dur.is_none()
                    && matches!(
                        self.kind,
                        Kind::Media {
                            media_type: MediaType::Video | MediaType::Audio,
                            ..
                        }
                    ))
    }

    pub(crate) fn fixed_end(&self) -> Option<Tick> {
        let Time::Offset(begin) = self.begin else {
            return None;
        };
        if begin < 0
            || self.guard.is_some()
            || !self.extra_times.is_empty()
            || !matches!(self.end, None | Some(Time::Offset(_)))
        {
            return None;
        }
        if self.dur.is_some() || (self.end.is_some() && self.repetitions == Some(1.)) {
            return crate::player::Active::scheduled_end(self, 0, Tick::MAX);
        }
        if self.repetitions != Some(1.) || self.repeat_dur.is_some() || self.templates.is_some() {
            return None;
        }
        let span = match self.kind {
            Kind::Inline { .. }
            | Kind::Media {
                media_type: MediaType::Image,
                ..
            } => 0,
            _ => self.fixed_cycle()?,
        };
        begin.checked_add(span.clamp(self.min, self.max))
    }

    // A known controlling child gives an upper bound for every parallel
    // branch, including negative syncbase offsets before the group ends.
    pub fn parallel_limit(&self, items: &[Self], base: Tick, limit: Tick) -> Tick {
        if self.dur.is_some() || self.end.is_some() {
            return limit;
        }
        let bound = |child: &Self| {
            if child.guard.is_some()
                || !child.extra_times.is_empty()
                || !matches!(child.begin, Time::Offset(_))
                || !matches!(child.end, None | Some(Time::Offset(_)))
            {
                return None;
            }
            crate::player::Active::scheduled_end(child, base, limit)
                .filter(|end| *end > child.begin.resolve(base))
        };
        match self.end_sync {
            EndSync::Child(i) => bound(&items[i]),
            EndSync::First => items.iter().filter_map(bound).min(),
            _ => None,
        }
        .unwrap_or(limit)
    }

    // A structural group has no media timing of its own.
    fn group(node: roxmltree::NodeId) -> Self {
        Self {
            templates: None,
            guard: None,
            initial: None,
            publish: None,
            cues: Box::default(),
            event_links: Box::default(),
            link_clock: false,
            sequence_link: None,
            node,
            restart: Restart::Always,
            fill: Fill::Remove,
            end_sync: EndSync::Last,
            min: 0,
            max: Tick::MAX,
            begin: Time::Offset(0),
            end: None,
            extra_times: Box::default(),
            dur: None,
            legacy_repeat: false,
            repetitions: Some(1.),
            repeat_dur: None,
            refresh_seconds: None,
            kind: Kind::Seq(Vec::new()),
        }
    }

    pub fn repeat_delay(&self) -> Tick {
        match self.begin {
            Time::Offset(v) if self.legacy_repeat => v.max(0),
            _ => 0,
        }
    }

    // A local link to a waiting child is a begin instance at activation time.
    // Bind after switch selection so excluded branches cannot fire a link.
    fn bind_links(
        &mut self,
        doc: &Document,
        links: &mut HashMap<&str, Vec<crate::timing::Input>>,
        plan: &mut crate::state::links::Plan,
        concurrent: bool,
        base: Option<Tick>,
        path: &mut Vec<crate::state::links::Ancestor>,
    ) -> Result<()> {
        // A resolved local fragment seeks the entire timeline. A waiting
        // destination instead receives a new begin instance at activation.
        let start = base
            .filter(|_| {
                self.guard.is_none()
                    && self.times().all(|(end, time)| {
                        end || matches!(time, Time::Offset(_) | Time::Indefinite)
                    })
            })
            .and_then(|base| {
                self.times()
                    .filter_map(|(end, time)| match (end, time) {
                        (false, Time::Offset(offset)) => base.checked_add(offset),
                        _ => None,
                    })
                    .filter(|t| *t < Tick::MAX)
                    .min()
            });
        let event_start = concurrent
            && self
                .times()
                .any(|(end, time)| !end && matches!(time, Time::Input(..) | Time::Sync { .. }));
        let waiting = concurrent && matches!(self.begin, Time::Indefinite) || event_start;
        let n = doc
            .get_node(self.node)
            .context("unknown playlist element")?;
        if let Some(id) = n
            .attribute("id")
            .or_else(|| n.attribute(("http://www.w3.org/XML/1998/namespace", "id")))
            && (links.contains_key(id) || (plan.has_templates() && (waiting || start.is_some())))
        {
            let mut actions = links.remove(id).unwrap_or_default();
            if plan.has_templates() {
                plan.targets.insert(id.to_owned(), self.node);
                actions.push(crate::timing::Input::Traverse(self.node));
            }
            if start.is_some() || (waiting && base.is_some() && self.guard.is_none()) {
                let destination = std::sync::Arc::new(crate::state::links::Destination {
                    activation_only: start.is_none() && !event_start,
                    first: start,
                    path: path.as_slice().into(),
                });
                plan.seeks
                    .extend(actions.iter().map(|&input| (input, destination.clone())));
            }
            if start.is_none() {
                ensure!(
                    waiting,
                    "link target {id} has no resolved start or waiting interval"
                );
                let mut times = std::mem::take(&mut self.extra_times).into_vec();
                times.extend(
                    actions
                        .into_iter()
                        .map(|input| (false, Time::Input(input, 0))),
                );
                self.extra_times = times.into_boxed_slice();
            }
        }
        if let Kind::Priority(schedule) = &mut self.kind {
            for class in &mut schedule.classes {
                class
                    .sequence
                    .bind_links(doc, links, plan, false, None, path)?;
            }
        }
        let sequence = matches!(self.kind, Kind::Seq(_));
        let mut cursor = if sequence || matches!(self.kind, Kind::Par(..)) {
            start
        } else {
            None
        };
        let mut unresolved = false;
        let ancestor = base
            .zip(cursor)
            .map(|(base, first)| crate::state::links::Ancestor {
                slot: 0,
                unresolved,
                first,
                limit: crate::player::Active::first_limit(self, base, first),
            });
        let concurrent = matches!(self.kind, Kind::Par(..) | Kind::Exclusive(..));
        if let Kind::Par(items, _)
        | Kind::Exclusive(items, _)
        | Kind::Choice(items)
        | Kind::Seq(items) = &mut self.kind
        {
            for (index, child) in items.iter_mut().enumerate() {
                if let Some(parent) = ancestor {
                    path.push(crate::state::links::Ancestor {
                        slot: index,
                        unresolved,
                        ..parent
                    });
                }
                child.bind_links(doc, links, plan, concurrent, cursor, path)?;
                if ancestor.is_some() {
                    path.pop();
                }
                if sequence {
                    cursor = cursor.and_then(|t| match child.fixed_end() {
                        Some(span) => t.checked_add(span),
                        // Add the measured span when a link is followed.
                        None if child.unresolved_media() => {
                            unresolved = true;
                            Some(t)
                        }
                        None => None,
                    });
                }
            }
        }
        Ok(())
    }
    pub fn inputs(&self, inputs: &mut std::collections::HashSet<crate::timing::Input>) {
        if let Some(routes) = self.initial.as_ref().and_then(|m| m.links.as_ref()) {
            inputs.extend(routes.inputs());
        }
        for plan in self.event_links.iter().chain(
            self.sequence_link
                .as_ref()
                .and_then(|link| link.events.as_deref()),
        ) {
            inputs.extend(
                plan.triggers
                    .iter()
                    .map(|&(trigger, _, _)| trigger)
                    .filter(|t| {
                        !matches!(
                            t,
                            crate::timing::Input::StateChange(_)
                                | crate::timing::Input::Boundary(..)
                                | crate::timing::Input::Forecast(..)
                        )
                    }),
            );
        }
        for (_, time) in self.times() {
            if let Time::Input(input, _) = time
                && !matches!(
                    input,
                    crate::timing::Input::Traverse(_)
                        | crate::timing::Input::StateChange(_)
                        | crate::timing::Input::Forecast(..)
                        | crate::timing::Input::Boundary(..)
                )
            {
                inputs.insert(input);
            }
        }
        match &self.kind {
            Kind::Choice(children)
            | Kind::Seq(children)
            | Kind::Par(children, _)
            | Kind::Exclusive(children, _) => {
                for child in children {
                    child.inputs(inputs);
                }
            }
            Kind::Priority(schedule) => {
                for class in &schedule.classes {
                    class.sequence.inputs(inputs);
                }
            }
            _ => {}
        }
    }
    pub fn times(&self) -> impl Iterator<Item = (bool, Time)> + '_ {
        std::iter::once((false, self.begin))
            .chain(self.end.map(|t| (true, t)))
            .chain(self.extra_times.iter().copied())
    }
    #[cfg(test)]
    pub fn first_resource(&self) -> Option<&Url> {
        self.first_source().map(|(url, _)| url)
    }
    pub fn first_source(&self) -> Option<(&Url, bool)> {
        if self.guard.is_some()
            || self.templates.as_ref().is_some_and(|t| t.source.is_some())
            || self.times().any(|(end, time)| {
                !end && matches!(time, Time::Input(crate::timing::Input::StateChange(_), _))
            })
        {
            return None;
        }
        match &self.kind {
            Kind::Choice(..)
            | Kind::Edit(..)
            | Kind::Exclusive(..)
            | Kind::Priority(_)
            | Kind::Inline { .. } => None,
            Kind::Media { src, text, .. } => Some((src, text.is_some())),
            Kind::Prefetch(src) => Some((src, crate::smil_text::text_path(src))),
            Kind::Seq(children) | Kind::Par(children, _) => {
                children.iter().find_map(Item::first_source)
            }
        }
    }
}
