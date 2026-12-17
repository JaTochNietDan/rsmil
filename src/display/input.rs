//! Route input only to the current playlist and only for declared triggers.
use crate::timing::Input;
use eframe::egui::{self, Event, Key, Rect};
use roxmltree::NodeId;
use std::{collections::HashSet, sync::mpsc, time::Instant};

pub(super) struct Hit {
    pub key: Option<char>,
    pub tab: u16,
    pub node: Option<NodeId>,
    pub bounds: Rect,
    pub visible: Rect,
    pub captures: bool,
    pub audio: bool,
    pub region: usize,
    pub activation: crate::timing::Tick,
}

impl Default for Hit {
    fn default() -> Self {
        Self {
            key: None,
            tab: 0,
            node: None,
            bounds: Rect::NOTHING,
            visible: Rect::NOTHING,
            captures: false,
            audio: false,
            region: 0,
            activation: 0,
        }
    }
}

impl Hit {
    pub fn link(
        area: &crate::area::Area,
        region: usize,
        activation: crate::timing::Tick,
        audio: bool,
    ) -> Self {
        Self {
            node: (!area.nohref).then_some(area.node),
            key: area.key,
            tab: area.tab,
            audio,
            region,
            activation,
            ..Self::default()
        }
    }

    fn available(&self) -> bool {
        self.audio || self.visible.is_positive()
    }
}

pub(super) fn pointer_position(i: &egui::InputState) -> Option<egui::Pos2> {
    if i.pointer.primary_clicked() {
        i.pointer.interact_pos()
    } else {
        i.pointer.hover_pos()
    }
}

pub(super) struct Router {
    triggers: HashSet<Input>,
    inside: HashSet<NodeId>,
    focus: Option<NodeId>,
    keyboard: bool,
    pub selects: bool,
    send: mpsc::SyncSender<(Input, Instant)>,
    wake: mpsc::SyncSender<()>,
}

impl Router {
    pub fn new(
        triggers: HashSet<Input>,
        send: mpsc::SyncSender<(Input, Instant)>,
        wake: mpsc::SyncSender<()>,
    ) -> Self {
        Self {
            selects: triggers
                .iter()
                .any(|i| matches!(i, Input::Activate(_) | Input::Focus(_) | Input::Blur(_))),
            triggers,
            inside: HashSet::new(),
            focus: None,
            keyboard: false,
            send,
            wake,
        }
    }

    fn emit(&self, input: Input) {
        if self.triggers.contains(&input) && self.send.try_send((input, Instant::now())).is_ok() {
            let _ = self.wake.try_send(());
        }
    }

    fn focusable(&self, node: NodeId) -> bool {
        [Input::Activate(node), Input::Focus(node), Input::Blur(node)]
            .iter()
            .any(|t| self.triggers.contains(t))
    }

    fn focus(&mut self, target: Option<NodeId>, keyboard: bool) {
        self.keyboard = keyboard;
        if self.focus == target {
            return;
        }
        if let Some(old) = self.focus.take() {
            self.emit(Input::Blur(old));
        }
        if let Some(new) = target {
            self.emit(Input::Focus(new));
        }
        self.focus = target;
    }

    fn pointer(&mut self, pos: Option<egui::Pos2>, hits: &[Hit], click: bool) -> bool {
        let mut inside = HashSet::new();
        let mut top = None;
        if let Some(pos) = pos {
            for hit in hits {
                if hit.bounds.contains(pos)
                    && let Some(id) = hit.node
                {
                    inside.insert(id);
                }
                if hit.captures && hit.visible.contains(pos) {
                    top = hit.node;
                }
            }
        }
        for id in self.inside.difference(&inside) {
            self.emit(Input::Leave(*id));
        }
        for id in inside.difference(&self.inside) {
            self.emit(Input::Enter(*id));
        }
        self.inside = inside;
        let target = top.filter(|id| self.focusable(*id));
        if click {
            self.focus(target, false);
            if let Some(id) = target {
                self.emit(Input::Activate(id));
            }
        }
        target.is_some()
    }

    fn key(&mut self, event: &Event, hits: &[Hit]) {
        match event {
            Event::Text(text) if text.chars().count() == 1 => {
                let key = text.chars().next().unwrap();
                self.emit(Input::Key(key));
                // Hits are in paint order. Unassigned media outrank named
                // regions. Within one region prefer the earliest active link,
                // breaking simultaneous activations in document order.
                let matching = || {
                    hits.iter()
                        .filter(|h| h.key == Some(key) && h.available() && h.node.is_some())
                };
                if let Some(front) = matching()
                    .rev()
                    .find(|h| h.region == 0)
                    .or_else(|| matching().next_back())
                    && let Some(id) = matching()
                        .filter(|h| h.region == front.region)
                        .filter_map(|h| h.node.map(|id| (h.activation, id)))
                        .min_by_key(|&(start, id)| (start, id.get()))
                        .map(|(_, id)| id)
                {
                    self.emit(Input::Activate(id));
                }
            }
            Event::Key {
                key: Key::Tab,
                pressed: true,
                repeat: false,
                modifiers,
                ..
            } => {
                let mut order: Vec<_> = hits
                    .iter()
                    .filter(|hit| hit.available())
                    .filter_map(|hit| hit.node.map(|id| (hit.tab, id)))
                    .filter(|(_, id)| self.focusable(*id))
                    .collect();
                order.sort_unstable_by_key(|(tab, id)| (*tab == 0, *tab, id.get()));
                order.dedup();
                if modifiers.shift {
                    order.reverse();
                }
                let next = order
                    .iter()
                    .position(|(_, id)| Some(*id) == self.focus)
                    .and_then(|i| order.get(i + 1))
                    .or(order.first())
                    .map(|&(_, id)| id);
                self.focus(next, true);
            }
            Event::Key {
                key: Key::Enter,
                pressed: true,
                repeat: false,
                ..
            } => {
                if let Some(id) = self.focus {
                    self.emit(Input::Activate(id));
                }
            }
            _ => {}
        }
    }

    pub fn route(&mut self, ui: &egui::Ui, hits: &[Hit], fullscreen: bool) -> Option<NodeId> {
        if let Some(id) = self.focus
            && !hits.iter().any(|h| h.node == Some(id) && h.available())
        {
            self.focus(None, false);
        }
        let hover = ui.input(|i| {
            for event in &i.events {
                self.key(event, hits);
            }
            self.pointer(pointer_position(i), hits, i.pointer.primary_clicked())
        });
        if hover {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        } else if !fullscreen {
            ui.ctx().set_cursor_icon(egui::CursorIcon::Default);
        }
        if self.keyboard
            && let Some(id) = self.focus
        {
            for hit in hits
                .iter()
                .filter(|h| h.node == Some(id) && h.visible.is_positive())
            {
                for (width, color) in [(4., egui::Color32::BLACK), (2., egui::Color32::WHITE)] {
                    ui.painter().rect_stroke(
                        hit.visible,
                        2.,
                        (width, color),
                        egui::StrokeKind::Inside,
                    );
                }
            }
            return Some(id);
        }
        None
    }
}

pub(super) fn focus_label(ui: &egui::Ui, label: &str, focus: Rect) {
    use egui::{Color32, FontId, TextFormat, text::LayoutJob};
    let screen = ui.max_rect();
    if screen.width() < 80. || screen.height() < 56. {
        return;
    }
    let mut job = LayoutJob::default();
    job.wrap.max_width = screen.width() - 48.;
    job.wrap.max_rows = 1;
    job.append(
        label,
        0.,
        TextFormat::simple(FontId::proportional(16.), Color32::WHITE),
    );
    let painter = ui.painter();
    let galley = painter.layout_job(job);
    let mut center = screen.center();
    let inset = 18. + galley.size().y / 2.;
    center.y = if focus.center().y > center.y {
        screen.top() + inset
    } else {
        screen.bottom() - inset
    };
    let rect = Rect::from_center_size(center, galley.size());
    painter.rect_filled(
        rect.expand2(egui::vec2(12., 6.)),
        6.,
        Color32::from_black_alpha(228),
    );
    painter.galley(rect.min, galley, Color32::WHITE);
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{pos2, vec2};
    fn router(inputs: &[Input]) -> (Router, mpsc::Receiver<(Input, Instant)>, mpsc::Receiver<()>) {
        let (send, read) = mpsc::sync_channel(128);
        let (wake, woken) = mpsc::sync_channel(1);
        (
            Router::new(inputs.iter().copied().collect(), send, wake),
            read,
            woken,
        )
    }
    fn hit(id: u32, x: f32) -> Hit {
        let bounds = Rect::from_min_size(pos2(x, 0.), vec2(100., 100.));
        Hit {
            node: Some(NodeId::new(id)),
            bounds,
            visible: bounds,
            captures: true,
            ..Default::default()
        }
    }
    #[test]
    fn overlapping_bounds_receive_entry_but_only_topmost_visible_media_activates() {
        let a = NodeId::new(1);
        let b = NodeId::new(2);
        let (mut router, read, wake) = router(&[
            Input::Enter(a),
            Input::Enter(b),
            Input::Leave(b),
            Input::Activate(a),
            Input::Activate(b),
        ]);
        let mut hits = [hit(1, 0.), hit(2, 50.)];
        assert!(router.pointer(Some(pos2(75., 20.)), &hits, true));
        assert!(wake.try_recv().is_ok());
        let got: Vec<_> = read.try_iter().map(|e| e.0).collect();
        assert!(got.contains(&Input::Enter(a)) && got.contains(&Input::Enter(b)));
        assert_eq!(got[2], Input::Activate(b));
        hits[1].visible = Rect::NOTHING;
        router.pointer(Some(pos2(75., 20.)), &hits, true);
        router.pointer(Some(pos2(25., 20.)), &hits, false);
        assert_eq!(
            read.try_iter().map(|e| e.0).collect::<Vec<_>>(),
            [Input::Activate(a), Input::Leave(b)]
        );
    }
    #[test]
    fn keyboard_focus_cycles_in_document_order_and_only_bound_keys_dispatch() {
        let a = NodeId::new(1);
        let b = NodeId::new(2);
        let (mut router, read, _wake) = router(&[
            Input::Focus(a),
            Input::Focus(b),
            Input::Blur(a),
            Input::Activate(b),
            Input::Key('k'),
        ]);
        let hits = [hit(2, 0.), hit(1, 100.)];
        let press = |key| Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Default::default(),
        };
        for event in [
            press(Key::Tab),
            press(Key::Tab),
            press(Key::Enter),
            Event::Text("x".into()),
            Event::Text("k".into()),
            press(Key::Escape),
        ] {
            router.key(&event, &hits);
        }
        assert_eq!(
            read.try_iter().map(|e| e.0).collect::<Vec<_>>(),
            [
                Input::Focus(a),
                Input::Blur(a),
                Input::Focus(b),
                Input::Activate(b),
                Input::Key('k')
            ]
        );
    }

    #[test]
    fn hotspot_keyboard_order_and_visible_shortcuts() {
        let [a, b, c] = [1, 2, 3].map(NodeId::new);
        let (mut r, read, _) = router(&[a, b, c].map(Input::Activate));
        let mut hits = [hit(1, 0.), hit(2, 100.), hit(3, 200.)];
        hits[1].tab = 3;
        hits[2].tab = 1;
        hits[1].key = Some('x');
        let tab = |shift| Event::Key {
            key: Key::Tab,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers {
                shift,
                ..Default::default()
            },
        };
        for (shift, id) in [(false, c), (false, b), (false, a), (false, c), (true, a)] {
            r.key(&tab(shift), &hits);
            assert_eq!(r.focus, Some(id));
        }
        r.key(&Event::Text("x".into()), &hits);
        hits[1].visible = Rect::NOTHING;
        r.key(&Event::Text("x".into()), &hits);
        assert_eq!(
            read.try_iter().map(|e| e.0).collect::<Vec<_>>(),
            [Input::Activate(b)]
        );
    }

    #[test]
    fn audio_shortcuts_follow_region_age_and_document_order_without_pointer_capture() {
        let [a, b, c] = [1, 2, 3].map(NodeId::new);
        let (mut r, read, _) = router(&[a, b, c].map(Input::Activate));
        let audio = |node| Hit {
            audio: true,
            key: Some('x'),
            node: Some(node),
            ..Default::default()
        };
        let mut hits = [audio(a), audio(b), hit(3, 0.)];
        hits[2].key = Some('x');
        hits[2].region = 2;
        hits[2].activation = -100;
        let key = Event::Text("x".into());
        r.key(&key, &hits);
        hits[1].activation = -1;
        r.key(&key, &hits);
        assert!(r.pointer(Some(pos2(1., 1.)), &hits, true));
        hits[0].region = 1;
        hits[1].region = 1;
        r.key(&key, &hits);
        assert!(!r.pointer(Some(pos2(1., 1.)), &hits[..2], true));
        assert_eq!(
            read.try_iter().map(|e| e.0).collect::<Vec<_>>(),
            [a, b, c, c].map(Input::Activate)
        );
    }

    #[test]
    fn audio_focus_is_cleared_before_enter_when_the_link_expires() {
        let id = NodeId::new(1);
        let (mut r, read, _) = router(&[Input::Focus(id), Input::Activate(id), Input::Blur(id)]);
        let audio = Hit {
            audio: true,
            node: Some(id),
            ..Default::default()
        };
        let ctx = egui::Context::default();
        for (hits, key) in [(&[audio][..], Key::Tab), (&[][..], Key::Enter)] {
            let event = Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Default::default(),
            };
            let _ = ctx.run(
                egui::RawInput {
                    events: vec![event],
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        r.route(ui, hits, false);
                    });
                },
            );
        }
        assert_eq!(
            read.try_iter().map(|e| e.0).collect::<Vec<_>>(),
            [Input::Focus(id), Input::Blur(id)]
        );
    }

    #[test]
    fn click_through_keeps_bounds_events_and_keyboard_focus() {
        let a = NodeId::new(1);
        let b = NodeId::new(2);
        let (mut r, read, _) = router(&[Input::Activate(a), Input::Activate(b), Input::Enter(b)]);
        let mut hits = [hit(1, 0.), hit(2, 0.)];
        hits[1].captures = false;
        r.pointer(Some(pos2(30., 30.)), &hits, true);
        assert_eq!(
            read.try_iter().map(|v| v.0).collect::<Vec<_>>(),
            [Input::Enter(b), Input::Activate(a)]
        );
        r.key(
            &Event::Key {
                key: Key::Tab,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Default::default(),
            },
            &hits,
        );
        assert_eq!(r.focus, Some(b));
        hits[1].captures = true;
        r.pointer(Some(pos2(30., 30.)), &hits, true);
        assert_eq!(read.try_recv().unwrap().0, Input::Activate(b));
    }
}
