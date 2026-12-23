//! The calendar: when the next episodes of the viewer's shows air, day by day.
//!
//! A list page in Filmography's two columns, with two tabs: the shows the viewer watches or has on
//! the Watchlist, and every show in the libraries. It reads the published [`CalendarView`] and owns
//! nothing but its preview poster; OK opens the show's page and never starts playback.

use std::borrow::Cow;
use std::os::raw::c_int;
use std::sync::Arc;

use plx_data::calendar::{CalendarView, Row, Scope, Status, Target};
use plx_machine::machine::{
    Canon, Cx, Effects, EntryId, FocusKey, Fx, GroupId, Handled, InputEvent, InputKind, Key, LogicalState, Machine,
    Measure, Tick,
};
use plx_machine::present::{PresentEvent, Provenance};
use plx_os::i18n::msg;
use plx_ui::a11y::{A11y, A11yPath, Role as A11yRole, Seg};
use plx_ui::consts::*;
use plx_ui::frame::Budget;
use plx_ui::route_screen::{RouteGround, RouteLayout};
use plx_ui::screen::{
    Activate, At, AxisMask, By, Dir, DrawFrame, EdgeRule, ElemKind, FocusSource, Focusable, GroupKind, GroupSpec,
    HitSource, Hover, Placed, RenderStrategy, Screen, ScreenEvent, Seat, Step, Stop,
};
use plx_ui::table::{Row as TRow, Section, TableView};
use plx_ui::widgets::{self, SelMark, TabGround, TabStrip};
use plx_ui::xfade::Xfade;
use plx_ui::{theme, Rect};

use super::registry::{AppFx, ContentArg, ContentLike, ContentReq, PageMemory};

/// This page's `AppArg::Extension` kind.
pub const KIND: u32 = 0x0ca1;

const COPY_W: f32 = 480.0;
const PILL_H: f32 = 60.0;
const STRIP_BAND: f32 = 128.0;
const STRIP_INSET: f32 = 20.0;
const TAB_GAP: f32 = widgets::STRIP_GAP_WIDE;
const PV: Rect = Rect::new(MARGIN_X, 330.0 + theme::space::SM, 420.0, 630.0);
const PV_SETTLE: f32 = 0.180;
/// Rows each side of the selected one that can be on screen, and so can be pointed at.
const NEAR_ROWS: usize = 16;

const TAB_GROUP: GroupId = GroupId(0);
const LIST_GROUP: GroupId = GroupId(1);
const FIRST_TAB: u32 = 0x100;
const FIRST_ROW: u32 = 0x1000;
const SCOPES: [Scope; 2] = [Scope::Mine, Scope::All];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Located {
    Tab(usize),
    Row(usize),
}

fn locate(elem: u32) -> Option<Located> {
    match elem {
        FIRST_ROW.. => Some(Located::Row((elem - FIRST_ROW) as usize)),
        FIRST_TAB.. => Some((elem - FIRST_TAB) as usize).filter(|i| *i < SCOPES.len()).map(Located::Tab),
        _ => None,
    }
}

fn elem_of(at: Located) -> u32 {
    match at {
        Located::Tab(i) => FIRST_TAB + i as u32,
        Located::Row(i) => FIRST_ROW + i as u32,
    }
}

fn scope_name(scope: Scope) -> &'static str {
    match scope {
        Scope::Mine => msg::calendar_scope_mine(),
        Scope::All => msg::calendar_scope_all(),
    }
}

fn route_layout(measure: &dyn Measure) -> RouteLayout {
    RouteLayout::screen_for_title(COPY_W, RouteLayout::screen().content.w, msg::calendar_page_title(), measure)
}

fn table_frame(measure: &dyn Measure) -> Rect {
    let l = route_layout(measure);
    let top = l.sectioned_table().y + STRIP_BAND - 20.0;
    Rect::new(l.content.x, top, l.content.w, (l.content.y + l.content.h - top + plx_ui::table::BOT_PAD).max(0.0))
}

fn preview_frame(layout: RouteLayout, measure: &dyn Measure) -> Rect {
    let text = layout.copy_text_frame(false, msg::calendar_page_title(), layout.action.y, measure);
    let copy_h = RouteLayout::copy_view(msg::calendar_page_copy(), theme::TEXT_READING).with_measure(measure).measure_h(text.w);
    let top = PV.y.max(text.y + copy_h + theme::space::LG);
    let height = PV.h.min((layout.narrative.y + layout.narrative.h - top).max(0.0));
    Rect::new(layout.narrative.x, top, PV.w * height / PV.h, height)
}

/// One line: the show, then "S2, E5 · Title · Channel", then the time or the "On Plex" mark.
fn table_row(row: &Row, utc_offset_s: i32) -> TRow {
    let what = if row.last > row.number {
        msg::calendar_row_batch(&row.number.to_string(), &row.last.to_string(), &row.season.to_string())
    } else {
        plx_ui::fmt::episode_kicker(i64::from(row.season), i64::from(row.number), &row.episode)
    };
    let detail = [what.as_str(), row.channel.as_str()].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" \u{b7} ");
    let out = TRow::new(row.show.clone()).server_label().detail(detail).server_detail().chevron(true);
    let value = if row.on_plex {
        Some(msg::calendar_row_on_plex().to_string())
    } else if row.at > 0 {
        plx_ui::fmt::clock_face(row.at, i64::from(utc_offset_s))
    } else {
        None
    };
    match value {
        Some(value) => out.value(value).value_dim(!row.on_plex),
        None => out,
    }
}

pub struct CalendarScreen {
    entry: EntryId,
    view: Arc<CalendarView>,
    /// The published rows the open tab lists, by index.
    shown: Vec<usize>,
    tabs: TabStrip,
    pop: widgets::CtlPop<1>,
    table: TableView,
    /// The poster drawn, and the one wanted once focus has rested on its row.
    preview: Option<(u16, String)>,
    want: Option<(u16, String)>,
    still: f32,
    fade: Xfade,
    ground: RouteGround,
    ground_ready: bool,
}

impl CalendarScreen {
    pub fn new<H: ContentLike>(entry: EntryId, cx: &Cx<'_, H>) -> Self {
        Self::with_view(entry, H::screen_inputs(cx).calendar.clone())
    }

    fn with_view(entry: EntryId, view: Arc<CalendarView>) -> Self {
        let mut table = TableView::page();
        table.tall_rows(true);
        let mut screen = Self {
            entry, view, shown: Vec::new(), tabs: TabStrip::new(), pop: widgets::CtlPop::new(), table,
            preview: None, want: None, still: 0.0, fade: Xfade::new(), ground: RouteGround::new(), ground_ready: false,
        };
        screen.rebuild(0, false);
        screen.preview = screen.poster(Some(0));
        screen.want = screen.preview.clone();
        screen
    }

    fn row(&self, i: usize) -> Option<&Row> {
        self.view.rows.get(*self.shown.get(i)?)
    }

    fn poster(&self, i: Option<usize>) -> Option<(u16, String)> {
        let row = self.row(i?)?;
        let sid = match &row.target {
            Target::Library { sid, .. } => *sid,
            Target::Catalog { .. } => self.view.art_server,
        };
        (!row.thumb.is_empty()).then(|| (sid.raw(), row.thumb.clone()))
    }

    fn selected_tab(&self) -> usize {
        SCOPES.iter().position(|s| *s == self.view.scope).unwrap_or(0)
    }

    fn rebuild(&mut self, sel: usize, slide: bool) {
        self.shown = self.view.rows.iter().enumerate()
            .filter(|(_, row)| self.view.scope == Scope::All || row.mine)
            .map(|(i, _)| i)
            .collect();
        let mut sections: Vec<Section> = Vec::new();
        let mut day = None;
        for &i in &self.shown {
            let row = &self.view.rows[i];
            if day != Some(row.day) {
                day = Some(row.day);
                sections.push(Section::new(plx_appkit::calendar_day::day_label(row.day, self.view.today)));
            }
            if let Some(section) = sections.last_mut() {
                section.rows.push(table_row(row, self.view.utc_offset_s));
            }
        }
        // placeholder-exempt: selects the empty list's words only; the page has no content standing behind them.
        self.table.set_empty_text(Some(match (self.view.status, self.view.scope) {
            (Status::Loading, _) => msg::calendar_state_loading(),
            (Status::Failed, _) => msg::calendar_state_failed(),
            (Status::Ready, Scope::Mine) => msg::calendar_empty_mine(),
            (Status::Ready, Scope::All) => msg::calendar_empty_all(),
        }));
        let sel = sel.min(self.shown.len().saturating_sub(1));
        self.table.set_sections(sections, sel as i32, slide);
    }

    fn at(&self, focus: Option<FocusKey<u32>>) -> Option<Located> {
        locate(focus.filter(|k| k.entry == self.entry)?.elem)
            .filter(|at| !matches!(at, Located::Row(i) if *i >= self.shown.len()))
    }

    fn key(&self, at: Located) -> FocusKey<u32> {
        FocusKey { entry: self.entry, elem: elem_of(at) }
    }

    fn tab_lays(&self, measure: &dyn Measure) -> Vec<widgets::StripLay> {
        widgets::strip_layout_measured(
            SCOPES.iter().map(|s| scope_name(*s).to_string()),
            route_layout(measure).content.x + STRIP_INSET + widgets::STRIP_PAD,
            theme::size::BODY,
            TAB_GAP,
            measure,
        )
    }

    fn pill_rects(&self, measure: &dyn Measure) -> Vec<Rect> {
        let top = route_layout(measure).content.y;
        self.tab_lays(measure).iter().map(|lay| widgets::strip_pill_rect(lay, top, PILL_H)).collect()
    }

    fn pick_tab<H: ContentLike>(&self, i: usize, fx: &mut Effects<'_, H>) {
        if let Some(scope) = SCOPES.get(i).filter(|s| **s != self.view.scope) {
            fx.push(Fx::App(AppFx::Content(ContentReq::CalendarScope(*scope))));
        }
    }

    fn activate<H: ContentLike>(&self, focus: Option<FocusKey<u32>>, fx: &mut Effects<'_, H>) {
        match self.at(focus) {
            Some(Located::Tab(i)) => self.pick_tab(i, fx),
            Some(Located::Row(i)) => {
                let Some(row) = self.row(i) else { return };
                let page = match &row.target {
                    Target::Library { sid, rk } => ContentArg::Detail { sid: *sid, rk: rk.clone() },
                    Target::Catalog { hex } => ContentArg::Catalog { hex: *hex },
                };
                fx.push(Fx::App(AppFx::Content(ContentReq::Push(page))));
            }
            None => {}
        }
    }

    fn tick<H: ContentLike>(&mut self, t: Tick, cx: &Cx<'_, H>, fx: &mut Effects<'_, H>) {
        let dt = t.dt();
        let published = &H::screen_inputs(cx).calendar;
        if self.view != *published {
            let other_tab = self.view.scope != published.scope;
            self.view = published.clone();
            let sel = if other_tab { 0 } else { self.table.sel.max(0) as usize };
            self.rebuild(sel, false);
            fx.invalidate(Provenance::Input);
        }
        let at = self.at(cx.focus.current);
        let (tab, row) = match at {
            Some(Located::Tab(i)) => (Some(i), None),
            Some(Located::Row(i)) => (None, Some(i)),
            None => (None, None),
        };
        self.table.list_focused = row.is_some();
        if let Some(i) = row {
            self.table.sel = i as i32;
        }
        self.pop.step(tab.map(|_| 0), dt);
        let lays = self.tab_lays(cx.measure);
        self.tabs.update(
            self.selected_tab() as i32,
            tab.map_or(-1, |i| i as i32),
            |i| widgets::strip_span(&lays, i, PILL_H),
            SelMark::Travels,
            dt,
        );
        self.table.update(dt, table_frame(cx.measure).h);

        let want = self.poster(row.or(Some(self.table.sel.max(0) as usize)));
        if want != self.want {
            self.want = want.clone();
            self.still = 0.0;
        }
        if want != self.preview {
            self.still += dt;
            if self.still >= PV_SETTLE && !self.fade.is_swapping() {
                self.fade.reload();
            }
        }
        if self.fade.tick(dt, true) {
            self.preview = want.clone();
            self.still = 0.0;
        }
        if want != self.preview || self.fade.is_swapping() {
            fx.note(PresentEvent::Motion);
        }
    }

    fn draw_content<H: ContentLike>(&mut self, f: &mut DrawFrame<'_, '_, H>) {
        let p = f.painter.translate((1.0 - f.page_alpha) * SCR_W, 0.0).alpha(f.page_alpha);
        if self.ground.draw_host(p) { f.request_frame(); }
        self.ground_ready = f.page_alpha >= 0.995;
        let layout = route_layout(f.measure);
        layout.draw_narrative(p, None, msg::calendar_page_title(), msg::calendar_page_copy(), f.measure);
        widgets::draw_strip(
            p, &self.tabs, &self.tab_lays(f.measure), layout.content.y, PILL_H, 0.0,
            TabGround::Plated { pop: self.pop.scale_with(0, f.press) },
        );
        let frame = table_frame(f.measure);
        self.table.draw_page(p, frame, f.measure);
        if let Some((sid, thumb)) = &self.preview {
            widgets::card(
                p.alpha(self.fade.alpha()),
                preview_frame(layout, f.measure),
                widgets::Art::Thumb { sid: *sid, key: thumb, res: (PV.w as c_int, PV.h as c_int) },
                theme::CARD_RING_RAD,
                false,
                1.0,
                0.0,
            );
        }
        widgets::continuous_scroll_rail(
            p,
            Rect::new(frame.x + frame.w - widgets::RAIL_W, frame.y, widgets::RAIL_W, frame.h),
            self.table.scroll_pos(),
            self.table.measured_height(),
            frame.h,
        );

        if !f.records_stops() {
            return;
        }
        let clip = Rect::new(layout.content.x, 0.0, SCR_W - layout.content.x, SCR_H);
        for (i, rect) in self.pill_rects(f.measure).into_iter().enumerate() {
            let key = self.key(Located::Tab(i));
            f.stop(p, Stop { key, rect, rest_rect: rect, clip, hover: Hover::Ignore, activate: Activate::Immediate });
        }
        let sel = self.table.sel.max(0) as usize;
        for i in sel.saturating_sub(NEAR_ROWS)..(sel + NEAR_ROWS).min(self.shown.len()) {
            let Some(rect) = self.table.row_rect(frame, i as i32) else { continue };
            let key = self.key(Located::Row(i));
            f.stop(p, Stop { key, rect, rest_rect: rect, clip: frame, hover: Hover::Focus, activate: Activate::Press });
        }
    }
}

impl LogicalState for CalendarScreen {
    fn write(&self, w: &mut Canon) {
        w.u32(self.selected_tab() as u32).u32(self.shown.len() as u32).f32(self.still);
        self.fade.write(w);
    }

    fn probe(&self, out: &mut String) {
        out.push_str(&format!(
            "calendar status={:?} scope={:?} rows={} shown={}",
            self.view.status, self.view.scope, self.view.rows.len(), self.shown.len()
        ));
    }
}

impl<H: ContentLike> Focusable<H> for CalendarScreen {
    fn groups(&self, cx: &Cx<'_, H>, out: &mut Vec<GroupSpec>) {
        let content = route_layout(cx.measure).content;
        out.push(GroupSpec {
            id: TAB_GROUP,
            kind: GroupKind::Row { wrap: false },
            seat: Seat::Remembered,
            reachable: AxisMask::VERTICAL,
            edge: [EdgeRule::Stop, EdgeRule::Geometric, EdgeRule::Stop, EdgeRule::Stop],
            extent: Rect::new(content.x, content.y, content.w, PILL_H),
            len: SCOPES.len(),
            elem: ElemKind::Control,
        });
        if !self.shown.is_empty() {
            out.push(GroupSpec {
                id: LIST_GROUP,
                kind: GroupKind::Column,
                seat: Seat::First,
                reachable: AxisMask::VERTICAL,
                edge: [EdgeRule::Geometric, EdgeRule::Stop, EdgeRule::Stop, EdgeRule::Stop],
                extent: table_frame(cx.measure),
                len: self.shown.len(),
                elem: ElemKind::Card,
            });
        }
    }

    fn group_of(&self, elem: &u32, _cx: &Cx<'_, H>) -> Option<GroupId> {
        match locate(*elem)? {
            Located::Tab(_) => Some(TAB_GROUP),
            Located::Row(i) => (i < self.shown.len()).then_some(LIST_GROUP),
        }
    }

    fn neighbour(&self, current: FocusKey<u32>, dir: Dir, _cx: &Cx<'_, H>) -> Step<u32> {
        let to = match (locate(current.elem), dir) {
            (Some(Located::Tab(i)), Dir::Left) if i > 0 => Located::Tab(i - 1),
            (Some(Located::Tab(i)), Dir::Right) if i + 1 < SCOPES.len() => Located::Tab(i + 1),
            (Some(Located::Row(i)), Dir::Up) if i > 0 => Located::Row(i - 1),
            (Some(Located::Row(i)), Dir::Down) if i + 1 < self.shown.len() => Located::Row(i + 1),
            _ => return Step::Edge,
        };
        Step::Move(self.key(to))
    }

    fn place(&self, elem: &u32, cx: &Cx<'_, H>, _at: At) -> Option<Placed> {
        let content = route_layout(cx.measure).content;
        let (rect, clip, i) = match locate(*elem)? {
            Located::Tab(i) => (
                *self.pill_rects(cx.measure).get(i)?,
                Rect::new(content.x, 0.0, SCR_W - content.x, SCR_H),
                i,
            ),
            Located::Row(i) => {
                let frame = table_frame(cx.measure);
                (self.table.row_frame(frame, i as i32)?, frame, i)
            }
        };
        Some(Placed { rect, rest_rect: rect, clip, index: Some(i as u32) })
    }

    fn reconcile(&self, want: FocusKey<u32>, _cx: &Cx<'_, H>) -> FocusKey<u32> {
        self.key(match locate(want.elem) {
            Some(Located::Tab(i)) => Located::Tab(i),
            Some(Located::Row(i)) if !self.shown.is_empty() => Located::Row(i.min(self.shown.len() - 1)),
            _ => Located::Tab(self.selected_tab()),
        })
    }

    /// UP from the list lands on the open tab, never on the other one: landing on a tab opens it.
    fn seat(&self, group: GroupId, _from: Placed, _cx: &Cx<'_, H>) -> FocusKey<u32> {
        self.key(if group == LIST_GROUP { Located::Row(0) } else { Located::Tab(self.selected_tab()) })
    }

    /// `calendar.tab.<i>` and `calendar.row.<i>`, by position; a row's subject is its show's ratingKey.
    fn a11y(&self, key: &u32, _cx: &Cx<'_, H>) -> Option<A11y<'_>> {
        match locate(*key)? {
            Located::Tab(i) => Some(A11y::new(A11yPath::new().name("tab").index(i), A11yRole::Tab).with_label(scope_name(SCOPES[i]))),
            Located::Row(i) => {
                let row = self.row(i)?;
                let a = A11y::new(A11yPath::new().name("row").index(i), A11yRole::Row).with_label(row.show.as_str());
                Some(match &row.target {
                    Target::Library { rk, .. } => a.with_subject(rk.as_str()),
                    Target::Catalog { .. } => a,
                })
            }
        }
    }

    fn a11y_elems(&self, g: GroupId, _cx: &Cx<'_, H>, out: &mut Vec<u32>) {
        if g == TAB_GROUP {
            out.extend((0..SCOPES.len()).map(|i| elem_of(Located::Tab(i))));
        } else if g == LIST_GROUP {
            out.extend((0..self.shown.len()).map(|i| elem_of(Located::Row(i))));
        }
    }

    fn a11y_find(&self, path: &A11yPath, _cx: &Cx<'_, H>) -> Option<u32> {
        let mut segs = path.segs();
        match (segs.next(), segs.next(), segs.next()) {
            (Some(Seg::Name("tab")), Some(Seg::Index(i)), None) if i < SCOPES.len() => Some(elem_of(Located::Tab(i))),
            (Some(Seg::Name("row")), Some(Seg::Index(i)), None) if i < self.shown.len() => Some(elem_of(Located::Row(i))),
            _ => None,
        }
    }
}

impl<H: ContentLike> Machine<H> for CalendarScreen {
    type Ev = ScreenEvent<H>;

    fn step(&mut self, ev: &Self::Ev, cx: &Cx<'_, H>, fx: &mut Effects<'_, H>) -> Handled {
        match ev {
            ScreenEvent::Tick(tick) => self.tick(*tick, cx, fx),
            ScreenEvent::FocusMoved { to, by, .. } => {
                match locate(to.elem) {
                    Some(Located::Tab(i)) => {
                        self.table.list_focused = false;
                        if !matches!(by, By::Pointer) {
                            self.pick_tab(i, fx);
                        }
                    }
                    Some(Located::Row(i)) => {
                        self.table.list_focused = true;
                        self.table.sel = i as i32;
                    }
                    None => {}
                }
                fx.invalidate(Provenance::Input);
            }
            ScreenEvent::Activate(elem) => self.activate(Some(FocusKey { entry: self.entry, elem: *elem }), fx),
            ScreenEvent::PressCommit(_) => self.activate(cx.focus.current, fx),
            ScreenEvent::Input(InputEvent { kind: InputKind::Key { key: Key::Back, .. }, .. }) => {
                fx.push(Fx::App(AppFx::Content(ContentReq::Back)));
            }
            ScreenEvent::Enter(_) | ScreenEvent::Cover | ScreenEvent::Uncover => {}
            ScreenEvent::WillLeave(plx_machine::machine::Leave::ForGood) | ScreenEvent::Unmount => {
                self.ground.reset();
                self.ground_ready = false;
            }
            _ => return Handled::No,
        }
        Handled::Yes
    }
}

impl<H: ContentLike> Screen<H> for CalendarScreen {
    fn name(&self) -> &'static str { "extension" }
    fn a11y_ns(&self) -> &'static str { "calendar" }
    fn state(&self) -> &dyn LogicalState { self }
    fn crumb(&self, _cx: &Cx<'_, H>) -> Option<Cow<'_, str>> { Some(Cow::Borrowed(msg::calendar_page_title())) }
    fn prepare(&mut self, _budget: &mut Budget, _cx: &Cx<'_, H>) {}
    fn draw(&mut self, f: &mut DrawFrame<'_, '_, H>) { self.draw_content(f); }
    fn render(&self) -> RenderStrategy { RenderStrategy::Page }
    fn focus_source(&self) -> FocusSource { FocusSource::Engine }
    fn hit_source(&self) -> HitSource { HitSource::Engine }
    fn ground_ready(&self) -> bool { self.ground_ready }
    fn memory_at(&self, _focus: Option<FocusKey<u32>>) -> PageMemory { PageMemory::None }
    fn as_any(&self) -> Option<&dyn std::any::Any> { Some(self) }
    fn as_any_mut(&mut self) -> Option<&mut dyn std::any::Any> { Some(self) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use plx_plex::plex::ServerId;

    fn row(show: &str, day: i64, mine: bool) -> Row {
        Row {
            day, at: day * 86_400 + 3_600, show: show.into(), season: 2, number: 5, last: 5, episode: "Pilot".into(),
            channel: "HBO".into(), thumb: format!("/{show}"), target: Target::Library { sid: ServerId::UNSET, rk: show.into() },
            copies: Vec::new(), mine, on_plex: false,
        }
    }

    fn page(scope: Scope, rows: Vec<Row>) -> CalendarScreen {
        CalendarScreen::with_view(EntryId(1), Arc::new(CalendarView {
            revision: 1, status: Status::Ready, scope, today: 10, rows: Arc::new(rows), ..Default::default()
        }))
    }

    #[test]
    fn each_day_is_a_section_and_my_shows_leaves_the_rest_out() {
        let rows = vec![row("a", 10, true), row("b", 10, false), row("c", 11, true)];
        let mine = page(Scope::Mine, rows.clone());
        assert_eq!(mine.table.sections.iter().map(|s| (s.header.as_str(), s.rows.len())).collect::<Vec<_>>(),
            [("Today", 1), ("Tomorrow", 1)]);
        assert_eq!(mine.row(1).unwrap().show, "c");
        assert_eq!(page(Scope::All, rows).table.n_rows(), 3);
    }

    #[test]
    fn a_line_tells_the_episode_the_channel_and_the_time() {
        let line = table_row(&row("a", 10, true), 0);
        assert_eq!(line.detail, "S2, E5 \u{b7} Pilot \u{b7} HBO");
        assert!(line.value.is_some());
        let held = table_row(&Row { on_plex: true, ..row("a", 10, true) }, 0);
        assert_eq!(held.value.as_deref(), Some("On Plex"));
        let batch = table_row(&Row { number: 1, last: 8, episode: String::new(), at: 0, ..row("a", 10, true) }, 0);
        assert_eq!((batch.detail.as_str(), batch.value), ("S2, E1\u{2013}8 \u{b7} HBO", None));
    }

    #[test]
    fn elements_and_places_answer_each_other() {
        for at in [Located::Tab(0), Located::Tab(1), Located::Row(0), Located::Row(900)] {
            assert_eq!(locate(elem_of(at)), Some(at));
        }
        assert_eq!(locate(0), None);
        assert_eq!(locate(FIRST_TAB + 2), None);
    }
}
