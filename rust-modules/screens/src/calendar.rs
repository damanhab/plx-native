//! The calendar: when the next episodes of the viewer's shows air, day by day.
//!
//! One list page in Filmography's two columns, opened two ways: from the top bar for the shows the
//! viewer watches or has on the Watchlist ([`KIND`]), and from a show's page for every announced
//! episode of that show ([`KIND_SHOW`]). It reads the published [`CalendarView`] and owns nothing but
//! its preview poster. OK on the first opens the show's page; it never starts playback.

use std::borrow::Cow;
use std::os::raw::c_int;
use std::sync::Arc;

use plx_data::calendar::{CalendarView, Row, Status, Target};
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
    Activate, At, AxisMask, Dir, DrawFrame, EdgeRule, ElemKind, FocusSource, Focusable, GroupKind, GroupSpec,
    HitSource, Hover, Placed, RenderStrategy, Screen, ScreenEvent, Seat, Step, Stop,
};
use plx_ui::table::{Row as TRow, Section, TableView};
use plx_ui::widgets;
use plx_ui::xfade::Xfade;
use plx_ui::{theme, Rect};

use super::registry::{AppFx, ContentArg, ContentLike, ContentReq, PageMemory};

/// The pages' `AppArg::Extension` kinds: every show, and the show whose page is underneath.
pub const KIND: u32 = 0x0ca1;
pub const KIND_SHOW: u32 = 0x0ca2;

const COPY_W: f32 = 480.0;
const PV: Rect = Rect::new(MARGIN_X, 330.0 + theme::space::SM, 420.0, 630.0);
const PV_SETTLE: f32 = 0.180;
/// Rows each side of the selected one that can be on screen, and so can be pointed at.
const NEAR_ROWS: usize = 16;

const LIST_GROUP: GroupId = GroupId(0);
const FIRST_ROW: u32 = 0x1000;

fn row_of(elem: u32) -> Option<usize> {
    elem.checked_sub(FIRST_ROW).map(|i| i as usize)
}

fn elem_of(row: usize) -> u32 {
    FIRST_ROW + row as u32
}

fn title(of_show: bool) -> &'static str {
    if of_show { msg::calendar_show_title() } else { msg::calendar_page_title() }
}

fn route_layout(of_show: bool, measure: &dyn Measure) -> RouteLayout {
    RouteLayout::screen_for_title(COPY_W, RouteLayout::screen().content.w, title(of_show), measure)
}

fn table_frame(of_show: bool, measure: &dyn Measure) -> Rect {
    let l = route_layout(of_show, measure);
    let top = l.sectioned_table().y;
    Rect::new(l.content.x, top, l.content.w, (l.content.y + l.content.h - top + plx_ui::table::BOT_PAD).max(0.0))
}

fn preview_frame(layout: RouteLayout, of_show: bool, measure: &dyn Measure) -> Rect {
    let text = layout.copy_text_frame(false, title(of_show), layout.action.y, measure);
    let copy_h = RouteLayout::copy_view(msg::calendar_page_copy(), theme::TEXT_READING).with_measure(measure).measure_h(text.w);
    let top = PV.y.max(text.y + copy_h + theme::space::LG);
    let height = PV.h.min((layout.narrative.y + layout.narrative.h - top).max(0.0));
    Rect::new(layout.narrative.x, top, PV.w * height / PV.h, height)
}

/// One line: the show, then "S2, E5 · Title · Channel", then the time or the "On Plex" mark. On a
/// show's own calendar the episode leads and the channel is under it.
fn table_row(row: &Row, of_show: bool, utc_offset_s: i32) -> TRow {
    let what = if row.last > row.number {
        msg::calendar_row_batch(&row.number.to_string(), &row.last.to_string(), &row.season.to_string())
    } else {
        plx_ui::fmt::episode_kicker(i64::from(row.season), i64::from(row.number), &row.episode)
    };
    let out = if of_show {
        TRow::new(what).server_label().detail(row.channel.clone()).server_detail()
    } else {
        let detail = [what.as_str(), row.channel.as_str()].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" \u{b7} ");
        TRow::new(row.show.clone()).server_label().detail(detail).server_detail().chevron(true)
    };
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
    of_show: bool,
    view: Arc<CalendarView>,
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
    pub fn new<H: ContentLike>(entry: EntryId, of_show: bool, cx: &Cx<'_, H>) -> Self {
        Self::with_view(entry, of_show, H::screen_inputs(cx).calendar.clone())
    }

    fn with_view(entry: EntryId, of_show: bool, view: Arc<CalendarView>) -> Self {
        let mut table = TableView::page();
        table.tall_rows(true);
        let mut screen = Self {
            entry, of_show, view, table,
            preview: None, want: None, still: 0.0, fade: Xfade::new(), ground: RouteGround::new(), ground_ready: false,
        };
        screen.rebuild(0, false);
        screen.preview = screen.poster(Some(0));
        screen.want = screen.preview.clone();
        screen
    }

    fn rows(&self) -> &[Row] {
        if self.of_show { self.view.show.as_ref().map_or(&[], |show| &show.rows) } else { &self.view.rows }
    }

    fn row(&self, i: usize) -> Option<&Row> {
        self.rows().get(i)
    }

    /// Focus stands on the empty list's one place when there is no row, so BACK always has a page to leave.
    fn places(&self) -> usize {
        self.rows().len().max(1)
    }

    fn poster(&self, i: Option<usize>) -> Option<(u16, String)> {
        let row = self.row(i?)?;
        let sid = match &row.target {
            Target::Library { sid, .. } => *sid,
            Target::Catalog { .. } => self.view.art_server,
        };
        (!row.thumb.is_empty()).then(|| (sid.raw(), row.thumb.clone()))
    }

    fn rebuild(&mut self, sel: usize, slide: bool) {
        let mut sections: Vec<Section> = Vec::new();
        let mut day = None;
        for row in self.rows() {
            if day != Some(row.day) {
                day = Some(row.day);
                sections.push(Section::new(plx_appkit::calendar_day::day_label(row.day, self.view.today)));
            }
            if let Some(section) = sections.last_mut() {
                section.rows.push(table_row(row, self.of_show, self.view.utc_offset_s));
            }
        }
        let sel = sel.min(self.places() - 1);
        // placeholder-exempt: selects the empty list's words only; the page has no content standing behind them.
        self.table.set_empty_text(Some(match (self.of_show, self.view.status) {
            (true, _) => msg::calendar_empty_show(),
            (false, Status::Loading) => msg::calendar_state_loading(),
            (false, Status::Failed) => msg::calendar_state_failed(),
            (false, Status::Ready) => msg::calendar_empty_mine(),
        }));
        self.table.set_sections(sections, sel as i32, slide);
    }

    fn at(&self, focus: Option<FocusKey<u32>>) -> Option<usize> {
        row_of(focus.filter(|k| k.entry == self.entry)?.elem).filter(|i| *i < self.rows().len())
    }

    fn key(&self, row: usize) -> FocusKey<u32> {
        FocusKey { entry: self.entry, elem: elem_of(row) }
    }

    fn activate<H: ContentLike>(&self, focus: Option<FocusKey<u32>>, fx: &mut Effects<'_, H>) {
        // A show's own calendar stands on that show's page: there is nowhere further to go.
        let Some(row) = self.at(focus).filter(|_| !self.of_show).and_then(|i| self.row(i)) else { return };
        let page = match &row.target {
            Target::Library { sid, rk } => ContentArg::Detail { sid: *sid, rk: rk.clone() },
            Target::Catalog { hex } => ContentArg::Catalog { hex: *hex },
        };
        fx.push(Fx::App(AppFx::Content(ContentReq::Push(page))));
    }

    fn tick<H: ContentLike>(&mut self, t: Tick, cx: &Cx<'_, H>, fx: &mut Effects<'_, H>) {
        let dt = t.dt();
        let published = &H::screen_inputs(cx).calendar;
        if self.view != *published {
            self.view = published.clone();
            self.rebuild(self.table.sel.max(0) as usize, false);
            fx.invalidate(Provenance::Input);
        }
        let row = self.at(cx.focus.current);
        self.table.list_focused = row.is_some();
        if let Some(i) = row {
            self.table.sel = i as i32;
        }
        self.table.update(dt, table_frame(self.of_show, cx.measure).h);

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
        let layout = route_layout(self.of_show, f.measure);
        layout.draw_narrative(p, None, title(self.of_show), msg::calendar_page_copy(), f.measure);
        let frame = table_frame(self.of_show, f.measure);
        self.table.draw_page(p, frame, f.measure);
        if let Some((sid, thumb)) = &self.preview {
            widgets::card(
                p.alpha(self.fade.alpha()),
                preview_frame(layout, self.of_show, f.measure),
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
        let sel = self.table.sel.max(0) as usize;
        for i in sel.saturating_sub(NEAR_ROWS)..(sel + NEAR_ROWS).min(self.rows().len()) {
            let Some(rect) = self.table.row_rect(frame, i as i32) else { continue };
            let key = self.key(i);
            f.stop(p, Stop { key, rect, rest_rect: rect, clip: frame, hover: Hover::Focus, activate: Activate::Press });
        }
    }
}

impl LogicalState for CalendarScreen {
    fn write(&self, w: &mut Canon) {
        w.bool(self.of_show).u32(self.rows().len() as u32).f32(self.still);
        self.fade.write(w);
    }

    fn probe(&self, out: &mut String) {
        out.push_str(&format!(
            "calendar status={:?} of_show={} rows={}", self.view.status, self.of_show, self.rows().len()
        ));
    }
}

impl<H: ContentLike> Focusable<H> for CalendarScreen {
    fn groups(&self, cx: &Cx<'_, H>, out: &mut Vec<GroupSpec>) {
        out.push(GroupSpec {
            id: LIST_GROUP,
            kind: GroupKind::Column,
            seat: Seat::First,
            reachable: AxisMask::VERTICAL,
            edge: [EdgeRule::Stop; 4],
            extent: table_frame(self.of_show, cx.measure),
            len: self.places(),
            elem: ElemKind::Card,
        });
    }

    fn group_of(&self, elem: &u32, _cx: &Cx<'_, H>) -> Option<GroupId> {
        row_of(*elem).filter(|i| *i < self.places()).map(|_| LIST_GROUP)
    }

    fn neighbour(&self, current: FocusKey<u32>, dir: Dir, _cx: &Cx<'_, H>) -> Step<u32> {
        match (row_of(current.elem), dir) {
            (Some(i), Dir::Up) if i > 0 => Step::Move(self.key(i - 1)),
            (Some(i), Dir::Down) if i + 1 < self.places() => Step::Move(self.key(i + 1)),
            _ => Step::Edge,
        }
    }

    fn place(&self, elem: &u32, cx: &Cx<'_, H>, _at: At) -> Option<Placed> {
        let i = row_of(*elem).filter(|i| *i < self.places())?;
        let frame = table_frame(self.of_show, cx.measure);
        let rect = if self.rows().is_empty() { frame } else { self.table.row_frame(frame, i as i32)? };
        Some(Placed { rect, rest_rect: rect, clip: frame, index: Some(i as u32) })
    }

    fn reconcile(&self, want: FocusKey<u32>, _cx: &Cx<'_, H>) -> FocusKey<u32> {
        self.key(row_of(want.elem).unwrap_or(0).min(self.places() - 1))
    }

    fn seat(&self, _group: GroupId, _from: Placed, _cx: &Cx<'_, H>) -> FocusKey<u32> {
        self.key(0)
    }

    /// `calendar.row.<i>`, by position; a row's subject is its show's ratingKey.
    fn a11y(&self, key: &u32, _cx: &Cx<'_, H>) -> Option<A11y<'_>> {
        let i = row_of(*key)?;
        let row = self.row(i)?;
        let a = A11y::new(A11yPath::new().name("row").index(i), A11yRole::Row).with_label(row.show.as_str());
        Some(match &row.target {
            Target::Library { rk, .. } => a.with_subject(rk.as_str()),
            Target::Catalog { .. } => a,
        })
    }

    fn a11y_elems(&self, _g: GroupId, _cx: &Cx<'_, H>, out: &mut Vec<u32>) {
        out.extend((0..self.rows().len()).map(elem_of));
    }

    fn a11y_find(&self, path: &A11yPath, _cx: &Cx<'_, H>) -> Option<u32> {
        let mut segs = path.segs();
        match (segs.next(), segs.next(), segs.next()) {
            (Some(Seg::Name("row")), Some(Seg::Index(i)), None) if i < self.rows().len() => Some(elem_of(i)),
            _ => None,
        }
    }
}

impl<H: ContentLike> Machine<H> for CalendarScreen {
    type Ev = ScreenEvent<H>;

    fn step(&mut self, ev: &Self::Ev, cx: &Cx<'_, H>, fx: &mut Effects<'_, H>) -> Handled {
        match ev {
            ScreenEvent::Tick(tick) => self.tick(*tick, cx, fx),
            ScreenEvent::FocusMoved { to, .. } => {
                if let Some(i) = self.at(Some(*to)) {
                    self.table.list_focused = true;
                    self.table.sel = i as i32;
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
    fn crumb(&self, _cx: &Cx<'_, H>) -> Option<Cow<'_, str>> { Some(Cow::Borrowed(title(self.of_show))) }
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
    use plx_data::calendar::ShowView;
    use plx_plex::plex::ServerId;

    fn row(show: &str, day: i64) -> Row {
        Row {
            day, at: day * 86_400 + 3_600, show: show.into(), season: 2, number: 5, last: 5, episode: "Pilot".into(),
            channel: "HBO".into(), thumb: format!("/{show}"), target: Target::Library { sid: ServerId::UNSET, rk: show.into() },
            aired: false, on_plex: false,
        }
    }

    fn page(of_show: bool, rows: Vec<Row>) -> CalendarScreen {
        let show = Some(Arc::new(ShowView { sid: ServerId::UNSET, rk: "x".into(), rows: vec![row("x", 40)] }));
        CalendarScreen::with_view(EntryId(1), of_show, Arc::new(CalendarView {
            revision: 1, status: Status::Ready, today: 10, rows: Arc::new(rows), show, ..Default::default()
        }))
    }

    #[test]
    fn each_day_is_a_section() {
        let page = page(false, vec![row("a", 10), row("b", 10), row("c", 11)]);
        assert_eq!(page.table.sections.iter().map(|s| (s.header.as_str(), s.rows.len())).collect::<Vec<_>>(),
            [("Today", 2), ("Tomorrow", 1)]);
        assert_eq!(page.row(2).unwrap().show, "c");
    }

    #[test]
    fn a_shows_own_calendar_lists_that_show_only() {
        let page = page(true, vec![row("a", 10)]);
        assert_eq!(page.rows().iter().map(|r| r.show.as_str()).collect::<Vec<_>>(), ["x"]);
        let line = table_row(&row("x", 40), true, 0);
        assert_eq!((line.label.as_str(), line.detail.as_str()), ("S2, E5 \u{b7} Pilot", "HBO"));
    }

    #[test]
    fn a_line_tells_the_episode_the_channel_and_the_time() {
        let line = table_row(&row("a", 10), false, 0);
        assert_eq!(line.detail, "S2, E5 \u{b7} Pilot \u{b7} HBO");
        assert!(line.value.is_some());
        let held = table_row(&Row { on_plex: true, ..row("a", 10) }, false, 0);
        assert_eq!(held.value.as_deref(), Some("On Plex"));
        let batch = table_row(&Row { number: 1, last: 8, episode: String::new(), at: 0, ..row("a", 10) }, false, 0);
        assert_eq!((batch.detail.as_str(), batch.value), ("S2, E1\u{2013}8 \u{b7} HBO", None));
    }

    #[test]
    fn an_empty_list_still_has_one_place_for_focus() {
        let page = page(false, Vec::new());
        assert_eq!((page.places(), page.at(Some(page.key(0)))), (1, None));
        assert_eq!((row_of(elem_of(900)), row_of(0)), (Some(900), None));
    }
}
