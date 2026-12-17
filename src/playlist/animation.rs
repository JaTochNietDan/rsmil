//! Compare sibling clocks without assuming when a wall clock or a user
//! action will occur. Their common origin cancels in target-relative time.
use super::{HashMap, Item, Node, Tick, Time, is_animation};
use crate::timing::Point;
use anyhow::{Context, Result, ensure};

#[derive(Clone, Copy, PartialEq)]
enum Base {
    Parent,
    Document,
    Trigger(usize),
    MediaEnd(usize),
}

#[derive(Clone, Copy)]
struct Stamp {
    base: Base,
    at: Tick,
}

#[derive(Clone, Copy, Default)]
struct Clock {
    begin: Option<Stamp>,
    end: Option<Stamp>,
    copy_span: Option<Tick>,
    priority: u64,
}

fn clocks(selected: &[Node], items: &[Item], order: &[usize], parent_limit: Tick) -> Vec<Clock> {
    let mut clocks = vec![Clock::default(); items.len()];
    for pos in 0..items.len() {
        let i = order.get(pos).copied().unwrap_or(pos);
        let item = &items[i];
        // A list of target starts can still anchor target.begin-relative
        // effects. A list on the effect itself would need several tracks.
        let multiple = item.extra_times.iter().any(|(end, _)| !end);
        if item.extra_times.iter().any(|(end, _)| *end) || (multiple && is_animation(selected[i])) {
            continue;
        }
        let resolve = |time: Time| match time {
            Time::Offset(at) => Some(Stamp {
                base: Base::Parent,
                at,
            }),
            Time::Document { at, .. } => Some(Stamp {
                base: Base::Document,
                at,
            }),
            Time::Sync {
                sibling,
                point,
                offset,
            } => {
                let source = match point {
                    Point::Begin => clocks[sibling].begin,
                    Point::End => clocks[sibling].end,
                    Point::Event(_) => None,
                }?;
                Some(Stamp {
                    at: source.at.saturating_add(offset),
                    ..source
                })
            }
            _ => None,
        };
        // A trigger can anchor its own dependents, even if its actual
        // start depends on an event or on a decoder reaching EOF.
        let start = resolve(item.begin).filter(|_| !multiple).unwrap_or(Stamp {
            base: Base::Trigger(i),
            at: 0,
        });
        // Rank only animation ancestors. An unrelated media syncbase
        // must not give its dependents higher priority than later tracks.
        let mut priority = if is_animation(selected[i]) {
            u64::from(item.node.get()) << 32
        } else {
            0
        };
        if let Time::Sync { sibling, .. } = item.begin {
            // A dependent wins a simultaneous start even if written first.
            let source = clocks[sibling].priority;
            if source > priority {
                // High bits retain the latest ancestor in document order.
                // The dependency traversal breaks ties among descendants.
                priority = (source & !u64::from(u32::MAX)) | (pos as u64 + 1);
            }
        }
        let limit = match item.end {
            None | Some(Time::Indefinite) => Some(Tick::MAX),
            Some(t) => resolve(t)
                .filter(|s| s.base == start.base && s.at >= start.at)
                .map(|s| s.at),
        };
        let cutoff = if start.base == Base::Parent {
            parent_limit
        } else {
            Tick::MAX
        };
        let end = limit
            .and_then(|limit| crate::player::Active::resolved_end(item, start.at, limit, cutoff))
            .map(|at| Stamp { at, ..start })
            .or_else(|| {
                // A single natural media interval can publish its duration
                // after preroll. Preserve its identity through sync chains.
                (item.dur.is_none()
                    && item.end.is_none()
                    && item.repetitions == Some(1.)
                    && matches!(
                        selected[i].tag_name().name(),
                        "audio" | "video" | "ref" | "textstream"
                    ))
                .then_some(Stamp {
                    base: Base::MediaEnd(i),
                    at: 0,
                })
            });
        clocks[i] = Clock {
            begin: Some(start),
            // Legacy end limits a single copy. The clock published to
            // syncbase listeners still covers the entire series.
            copy_span: limit.map(|at| at.saturating_sub(start.at)),
            end,
            priority,
        };
    }
    clocks
}

// Keep the animation in the par for endsync and timing references. Compile
// its effect into the target's tracks so rendering and audio need no lookup.
pub(super) fn animation_targets<'a, 'i>(
    selected: &[Node<'a, 'i>],
    ids: &HashMap<&str, usize>,
    media_ids: &HashMap<&str, Option<roxmltree::NodeId>>,
    items: &[Item],
    order: &[usize],
    parent_limit: Tick,
) -> Result<HashMap<roxmltree::NodeId, Vec<crate::layout::Animation<'a, 'i>>>> {
    let mut targets = HashMap::new();
    let clocks = clocks(selected, items, order, parent_limit);
    for (i, &node) in selected
        .iter()
        .enumerate()
        .filter(|(_, n)| is_animation(**n))
    {
        let id = node
            .attribute("targetElement")
            .context("parallel animation requires targetElement")?;
        let Some(&index) = ids.get(id) else {
            ensure!(
                !media_ids.contains_key(id),
                "animation target {id} must be in the same selected par"
            );
            // An unresolved IDREF contributes timing but has no visual effect.
            continue;
        };
        let target = selected[index];
        ensure!(
            matches!(
                target.tag_name().name(),
                "brush" | "smilText" | "img" | "video" | "audio" | "ref" | "text" | "textstream"
            ),
            "animation target {id} must be media"
        );
        ensure!(
            !node.has_attribute("expr"),
            "conditional parallel animations are unsupported"
        );
        let start = clocks[i]
            .begin
            .context("animation requires a single start")?;
        let origin = clocks[index]
            .begin
            .context("animation target requires a single start")?;
        let from_end = start.base == Base::MediaEnd(index);
        ensure!(
            from_end || origin.base == start.base,
            "animation start must share a clock with {id}, use {id}.begin with an offset"
        );
        let mut end_offset = None;
        let span = match items[i].end {
            None | Some(Time::Indefinite) => None,
            Some(_) => {
                if items[i].legacy_repeat && clocks[i].copy_span.is_some() {
                    clocks[i].copy_span
                } else if let Some(end) = clocks[i].end {
                    Some(end.at.saturating_sub(start.at))
                } else if !from_end
                    && let Some(Time::Sync {
                        sibling,
                        point: Point::End,
                        offset,
                    }) = items[i].end
                    && sibling == index
                    && clocks[index]
                        .end
                        .is_some_and(|s| s.base == Base::MediaEnd(index))
                {
                    end_offset = Some(offset);
                    None
                } else {
                    anyhow::bail!("animation end must resolve on the same clock as its start")
                }
            }
        };
        let window = crate::layout::AnimationWindow {
            begin: if from_end {
                start.at
            } else {
                start.at.saturating_sub(origin.at)
            },
            from_end,
            copy_delay: items[i].repeat_delay(),
            end_offset,
            span,
            order: clocks[i].priority,
        };
        targets
            .entry(target.id())
            .or_insert_with(Vec::new)
            .push(crate::layout::Animation {
                node,
                window: Some(window),
            });
    }
    Ok(targets)
}
