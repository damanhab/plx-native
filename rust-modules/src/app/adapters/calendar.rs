//! Runner for the calendar of upcoming episodes ([`plx_data::calendar`]).
//!
//! It asks each server which shows the viewer has watched and which of the Watchlist's it holds, and
//! TVmaze about those shows and the rest of the Watchlist, one at a time. An answer is kept on disk and stands for about a week, so a normal day
//! asks about a few shows or none. A show whose page is opened goes first. What is known lands on the
//! frame thread as one new [`CalendarView`]. A question names a show, never the viewer or an account.
//!
//! One worker at a time, a few shows per turn. Nothing is asked while a film is playing.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::sync::Arc;
use std::time::Duration;

use plx_data::calendar::{
    self, Book, CalendarView, Clock, Entry, Held, LibraryShow, Row, ShowView, Status, Want, Wished, ANSWER_BYTE_LIMIT,
    STORED_BYTE_LIMIT,
};
use plx_plex::plex::{Client, ServerId};

use super::install_files;

pub(crate) const BOOK_FILE_NAME: &str = "calendar.json";

/// The watched shows are read again this often in the background, and this often for an open page.
const LIBRARY_AGE_S: i64 = 6 * 3_600;
const LIBRARY_AGE_OPEN_S: i64 = 10 * 60;
/// After a failure: the wait in the background, and for an open page.
const RETRY_S: i64 = 15 * 60;
const RETRY_OPEN_S: i64 = 60;
/// The first run waits this long, so a boot's own requests come first; an open page does not wait.
const BOOT_WAIT_MS: u32 = 20_000;
/// How often the frame looks for something to do.
const LOOK_EVERY_MS: u32 = 500;

/// Shows asked about in one turn of the worker; the next turn follows at once while more are owed.
const TURN: usize = 8;
/// The source allows 20 questions in 10 seconds.
const PAUSE: Duration = Duration::from_millis(500);
const PAGE: i64 = 100;
/// The newest episodes read per library, to know which of today's are already there.
const NEWEST: i64 = 200;

/// What the frame knows, for one look.
pub(crate) struct Now {
    pub ms: u32,
    pub clock: Clock,
    /// The calendar is the page on screen.
    pub open: bool,
    pub main_ui: bool,
    pub playing: bool,
}

/// The show whose page is open.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ShowRef {
    pub sid: ServerId,
    pub rk: String,
}

/// Whose shows: another profile or another set of servers starts over.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Household {
    pub profile: u32,
    pub servers: Vec<ServerId>,
    pub wished: Vec<Wished>,
    pub art_server: ServerId,
}

struct Job {
    /// Only this show: its page is waiting.
    show: Option<ShowRef>,
    book: Arc<Book>,
    library: Option<Arc<Vec<LibraryShow>>>,
    scan: bool,
    who: Household,
    dirs: Vec<PathBuf>,
    read_disk: bool,
    clock: Clock,
    hurry: Arc<AtomicBool>,
}

struct Landed {
    who: Household,
    book: Arc<Book>,
    clock: Clock,
    failed: bool,
    what: What,
}

enum What {
    Show { show: ShowRef, rows: Vec<Row> },
    /// `library`: `None` when no server answered and none had before. `owed`: more shows to ask about.
    Everything { library: Option<Arc<Vec<LibraryShow>>>, scanned: bool, owed: bool, rows: Vec<Row> },
}

/// What the published rows were built for.
#[derive(Clone, PartialEq)]
struct Built {
    who: Household,
    today: i64,
    utc_offset_s: i32,
}

pub(crate) struct CalendarDriver {
    disabled: bool,
    dirs: Vec<PathBuf>,
    slot: Option<Receiver<Landed>>,
    /// Raised to end the worker's turn early: a show page is waiting.
    hurry: Arc<AtomicBool>,
    book: Arc<Book>,
    read_disk: bool,
    library: Option<Arc<Vec<LibraryShow>>>,
    library_at: i64,
    owed: bool,
    failed_at: Option<i64>,
    built: Option<Built>,
    /// The open show page's show, and when it was last looked up, with whether that failed.
    show: Option<ShowRef>,
    show_at: Option<(i64, bool)>,
    looked_ms: Option<u32>,
    first_ms: Option<u32>,
    view: Arc<CalendarView>,
}

impl CalendarDriver {
    pub(crate) fn live() -> Self {
        Self { disabled: false, dirs: plx_base::paths::calendar_dirs(), ..Self::disabled() }
    }

    /// Inert, for controlled hosts and tests: no IO, and a page that says it is loading.
    pub(crate) fn disabled() -> Self {
        Self {
            disabled: true, dirs: Vec::new(), slot: None, hurry: Arc::default(), book: Arc::default(), read_disk: true,
            library: None, library_at: 0, owed: false, failed_at: None, built: None, show: None, show_at: None,
            looked_ms: None, first_ms: None, view: Arc::default(),
        }
    }

    pub(crate) fn view(&self) -> &Arc<CalendarView> { &self.view }

    fn publish(&mut self, change: impl FnOnce(&mut CalendarView)) {
        let mut next = CalendarView::clone(&self.view);
        change(&mut next);
        next.revision += 1;
        self.view = Arc::new(next);
    }

    /// "Delete all local data": forget everything held; the files go with the app's sweep.
    pub(crate) fn erased(&mut self) {
        let revision = self.view.revision + 1;
        self.hurry.store(true, Ordering::Relaxed);
        let (disabled, dirs) = (self.disabled, std::mem::take(&mut self.dirs));
        *self = Self { disabled, dirs, view: Arc::new(CalendarView { revision, ..Default::default() }), ..Self::disabled() };
    }

    /// Is it time to look? Cheap enough for every frame; the caller gathers a [`Household`] only then.
    pub(crate) fn due(&mut self, ms: u32) -> bool {
        if self.disabled { return false; }
        let due = self.looked_ms.is_none_or(|at| ms.wrapping_sub(at) >= LOOK_EVERY_MS);
        if due { self.looked_ms = Some(ms); }
        due
    }

    /// The show page now open; `None` keeps the last one, whose own calendar can be the page on top.
    pub(crate) fn note_show(&mut self, show: Option<ShowRef>) {
        let Some(show) = show else { return };
        if self.show.as_ref() == Some(&show) { return; }
        self.show = Some(show);
        self.show_at = None;
        if self.view.show.is_some() { self.publish(|view| view.show = None); }
    }

    pub(crate) fn look(&mut self, now: &Now, who: Household) {
        self.land(&who);
        let show = self.show.clone().filter(|_| self.show_at.is_none_or(|(at, failed)| {
            failed && !(0..RETRY_OPEN_S).contains(&(now.clock.unix_s - at))
        }));
        if self.slot.is_some() {
            if show.is_some() { self.hurry.store(true, Ordering::Relaxed); }
            return;
        }
        let first = *self.first_ms.get_or_insert(now.ms);
        if who.servers.is_empty() || !now.main_ui || now.playing { return; }
        let same_seat = self.built.as_ref().is_some_and(|b| b.who.profile == who.profile && b.who.servers == who.servers);
        let mut scan = false;
        if show.is_none() {
            if !now.open && now.ms.wrapping_sub(first) < BOOT_WAIT_MS { return; }
            let since = |at: i64, age: i64| (0..age).contains(&(now.clock.unix_s - at));
            if self.failed_at.is_some_and(|at| since(at, if now.open { RETRY_OPEN_S } else { RETRY_S })) { return; }
            scan = !same_seat || self.library.is_none()
                || self.built.as_ref().is_some_and(|b| b.who.wished != who.wished)
                || !since(self.library_at, if now.open { LIBRARY_AGE_OPEN_S } else { LIBRARY_AGE_S });
            let current = self.built.as_ref().is_some_and(|b| {
                b.who == who && b.today == now.clock.today() && b.utc_offset_s == now.clock.utc_offset_s
            });
            if !scan && !self.owed && current { return; }
        }
        self.hurry = Arc::default();
        let job = Job {
            show, book: self.book.clone(), library: self.library.clone().filter(|_| same_seat), scan, who,
            dirs: self.dirs.clone(), read_disk: self.read_disk, clock: now.clock, hurry: self.hurry.clone(),
        };
        let (tx, rx) = std::sync::mpsc::channel();
        if plx_base::task::spawn_small("calendar", move || {
            let _ = tx.send(run(job));
            plx_machine::present::wake_from_worker();
        }) {
            self.slot = Some(rx);
        } else {
            self.failed_at = Some(now.clock.unix_s);
        }
    }

    fn land(&mut self, who: &Household) {
        let Some(rx) = &self.slot else { return };
        let landed = match rx.try_recv() {
            Ok(landed) => landed,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => { self.slot = None; return; }
        };
        self.slot = None;
        self.read_disk = false;
        self.book = landed.book;
        let clock = landed.clock;
        match landed.what {
            What::Show { show, rows } => {
                // Another show's page was opened meanwhile: this answer waits in the book.
                if self.show.as_ref() != Some(&show) { return; }
                self.show_at = Some((clock.unix_s, landed.failed));
                self.publish(|view| {
                    view.today = clock.today();
                    view.utc_offset_s = clock.utc_offset_s;
                    view.show = Some(Arc::new(ShowView { sid: show.sid, rk: show.rk, rows }));
                });
            }
            What::Everything { library, scanned, owed, rows } => {
                self.failed_at = landed.failed.then_some(clock.unix_s);
                // The profile or the servers changed while the worker ran: its answer is somebody else's.
                if landed.who.profile != who.profile || landed.who.servers != who.servers {
                    self.library = None;
                    self.built = None;
                    self.publish(|view| { view.rows = Arc::default(); view.status = Status::Loading; });
                    return;
                }
                self.library = library;
                self.owed = owed;
                if scanned { self.library_at = clock.unix_s; }
                let status = match (rows.is_empty(), landed.failed, owed) {
                    (true, true, _) => Status::Failed,
                    (true, false, true) => Status::Loading,
                    _ => Status::Ready,
                };
                let art_server = landed.who.art_server;
                self.built = Some(Built { who: landed.who, today: clock.today(), utc_offset_s: clock.utc_offset_s });
                self.publish(|view| {
                    view.status = status;
                    view.today = clock.today();
                    view.utc_offset_s = clock.utc_offset_s;
                    view.art_server = art_server;
                    view.rows = Arc::new(rows);
                });
            }
        }
    }
}

fn run(job: Job) -> Landed {
    let mut book = job.book.clone();
    if job.read_disk {
        if let Some(saved) = read_book(&job.dirs) { book = Arc::new(saved); }
    }
    let mut asked = 0;
    let (failed, what) = match &job.show {
        Some(show) => run_show(&job, show, &mut book, &mut asked),
        None => run_everything(&job, &mut book, &mut asked),
    };
    if asked > 0 { write_book(&job.dirs, &book); }
    let (kind, rows) = match &what {
        What::Show { rows, .. } => ("show", rows.len()),
        What::Everything { rows, .. } => ("everything", rows.len()),
    };
    plx_base::eventlog::log(&format!(
        "calendar: turn={kind} scan={} asked={asked} known={} rows={rows} failed={failed}", job.scan, book.entries.len()
    ));
    Landed { who: job.who, book, clock: job.clock, failed, what }
}

fn run_show(job: &Job, show: &ShowRef, book: &mut Arc<Book>, asked: &mut usize) -> (bool, What) {
    let answer = |rows| What::Show { show: show.clone(), rows };
    let known = job.library.iter().flat_map(|l| l.iter()).find(|s| s.sid == show.sid && s.rk == show.rk).cloned();
    let client = plx_plex::plex::client_for(show.sid);
    let Some(item) = known.or_else(|| Some(library_show(show.sid, client?.metadata_background(&show.rk)?))) else {
        return (true, answer(Vec::new()));
    };
    let mut failed = false;
    if book.owes(&item.want, job.clock.unix_s, true) {
        *asked += 1;
        failed = !ask(book, &item.want, job.clock.unix_s);
    }
    let mut rows = calendar::build_show(book, &item, &Held::new(), job.clock);
    if rows.iter().any(|row| row.aired) {
        rows = calendar::build_show(book, &item, &held(&[show.sid]), job.clock);
    }
    (failed, answer(rows))
}

fn run_everything(job: &Job, book: &mut Arc<Book>, asked: &mut usize) -> (bool, What) {
    let mut library = job.library.clone();
    let mut scanned = false;
    if job.scan {
        if let Some(new) = scan(&job.who) {
            library = Some(Arc::new(new));
            scanned = true;
        }
    }
    let mut failed = job.scan && !scanned;
    let shows: &[LibraryShow] = library.as_ref().map_or(&[], |l| l);
    let now = job.clock.unix_s;
    let wants = calendar::wants(shows, &job.who.wished);
    let mut owed = false;
    for want in wants.iter().filter(|want| job.book.owes(want, now, false)) {
        // The book from disk can know it already.
        if !book.owes(want, now, false) { continue; }
        if *asked == TURN || job.hurry.load(Ordering::Relaxed) { owed = true; break; }
        if *asked > 0 { std::thread::sleep(PAUSE); }
        *asked += 1;
        if !ask(book, want, now) { failed = true; owed = true; break; }
    }
    let mut rows = calendar::build(book, shows, &job.who.wished, &Held::new(), job.clock);
    // What the servers hold matters only for an episode that is out, and is asked once all are known.
    if !owed && rows.iter().any(|row| row.aired) {
        rows = calendar::build(book, shows, &job.who.wished, &held(&job.who.servers), job.clock);
    }
    (failed, What::Everything { library, scanned, owed, rows })
}

/// Ask about one show and keep the answer. `false`: the source could not be reached, ask again later.
fn ask(book: &mut Arc<Book>, want: &Want, now: i64) -> bool {
    let mut found = None;
    for question in want.asks(book.get(want)) {
        match get(question.url()) {
            Answer::Body(body) => found = want.read(&question, &body),
            Answer::Nothing => {}
            Answer::Failed => return false,
        }
        if found.is_some() { break; }
    }
    let mut entry = Entry { asked_at: now, ..Default::default() };
    if let Some((show, next)) = found {
        if next {
            match get(&calendar::episodes_url(&show)) {
                Answer::Body(body) => entry.airings = calendar::read_airings(&body, now).unwrap_or_default(),
                Answer::Nothing => {}
                Answer::Failed => return false,
            }
        }
        entry.show = Some(show);
    }
    Arc::make_mut(book).put(want, entry);
    true
}

enum Answer {
    Body(Vec<u8>),
    /// The source answered that it has none, or with more than can be read.
    Nothing,
    Failed,
}

fn get(url: &str) -> Answer {
    match plx_net::net::https_get_public_bulk(url, ANSWER_BYTE_LIMIT) {
        Ok(reply) if reply.status == 200 => Answer::Body(reply.body),
        Ok(reply) if reply.status == 404 => Answer::Nothing,
        Ok(reply) => {
            plx_base::eventlog::log(&format!("calendar: the source answered status={}", reply.status));
            Answer::Failed
        }
        Err(failure) if failure.too_large() => Answer::Nothing,
        Err(failure) => {
            plx_base::eventlog::log(&format!("calendar: the source did not answer cause={:?}", failure.cause));
            Answer::Failed
        }
    }
}

fn library_show(sid: ServerId, item: plx_plex::plex::Metadata) -> LibraryShow {
    let ids = plx_plex::plex::CatalogIds::of(&item);
    LibraryShow {
        sid,
        want: Want { tvdb: ids.tvdb, imdb: ids.imdb, title: item.title, year: i32::try_from(item.year).unwrap_or(0) },
        rk: item.rating_key,
        guid: item.guid,
        thumb: item.thumb,
    }
}

/// Every TV library of every server that answers. `None`: none did.
fn tv_libraries(servers: &[ServerId], mut each: impl FnMut(&Client, ServerId, i64)) -> Option<()> {
    let mut answered = None;
    for &sid in servers {
        let Some(client) = plx_plex::plex::client_for(sid) else { continue };
        let Some(sections) = client.sections() else { continue };
        answered = Some(());
        for section in sections.directory.iter().filter(|d| d.kind == "show") {
            if let Ok(key) = section.key.parse() { each(client, sid, key); }
        }
    }
    answered
}

fn pair(k: &str, v: &str) -> (String, String) { (k.to_owned(), v.to_owned()) }

/// The shows of the servers the calendar follows: watched, or on the Watchlist. `None`: no server answered.
fn scan(who: &Household) -> Option<Vec<LibraryShow>> {
    let mut shows = watched(&who.servers)?;
    let seen = shows.len();
    let guids: Vec<String> = who.wished.iter().map(|wish| wish.guid.clone()).collect();
    for &sid in &who.servers {
        let found = plx_plex::plex::client_for(sid).and_then(|client| client.shows_by_guids(&guids)).unwrap_or_default();
        for show in found.into_iter().map(|item| library_show(sid, item)) {
            if !shows.iter().any(|s| s.sid == show.sid && s.rk == show.rk) { shows.push(show); }
        }
    }
    plx_base::eventlog::log(&format!("calendar: watched={seen} more on the Watchlist={}", shows.len() - seen));
    Some(shows)
}

/// The shows the viewer has watched some of, the most recent first. The servers do the choosing, so
/// only those are read, however many the libraries hold. `lastViewedAt` cannot choose: a show whose
/// episodes were marked elsewhere has watched episodes and no date of its own.
fn watched(servers: &[ServerId]) -> Option<Vec<LibraryShow>> {
    let mut found: Vec<(i64, LibraryShow)> = Vec::new();
    let filters = [pair("type", "2"), pair("viewedLeafCount>>", "0"), pair("includeGuids", "1")];
    tv_libraries(servers, |client, sid, section_key| {
        let mut start = 0;
        loop {
            let query = plx_plex::plex::SectionQuery {
                section_key, sort: "lastViewedAt:desc", filters: &filters, start, size: PAGE, include_meta: false,
            };
            let Some(page) = client.section_items_query(&query) else { return };
            let got = page.metadata.len() as i64;
            // A server that ignores the filter lists its whole library: stop at the first unwatched page.
            let any = page.metadata.iter().any(|item| item.viewed_leaf_count > 0);
            found.extend(page.metadata.into_iter().filter(|item| item.viewed_leaf_count > 0)
                .map(|item| (item.last_viewed_at, library_show(sid, item))));
            start += got;
            if got < PAGE || !any { return; }
        }
    })?;
    found.sort_by_key(|(at, _)| std::cmp::Reverse(*at));
    Some(found.into_iter().map(|(_, show)| show).collect())
}

/// The newest episodes on these servers.
fn held(servers: &[ServerId]) -> Held {
    let mut out = Held::new();
    let filters = [pair("type", "4")];
    let number = |n: i64| i32::try_from(n).unwrap_or(0);
    tv_libraries(servers, |client, sid, section_key| {
        let query = plx_plex::plex::SectionQuery {
            section_key, sort: "originallyAvailableAt:desc", filters: &filters, start: 0, size: NEWEST, include_meta: false,
        };
        out.extend(client.section_items_query(&query).map(|page| page.metadata).unwrap_or_default().into_iter()
            .map(|item| (sid, item.grandparent_rating_key, number(item.parent_index.unwrap_or(0)), number(item.index))));
    });
    out
}

fn read_book(dirs: &[PathBuf]) -> Option<Book> {
    dirs.iter().find_map(|dir: &PathBuf| {
        let path: &Path = &dir.join(BOOK_FILE_NAME);
        Book::from_json(&install_files::read_bounded(dir, path, false, STORED_BYTE_LIMIT).ok()?)
    })
}

fn write_book(dirs: &[PathBuf], book: &Book) {
    let bytes = book.to_json();
    if !dirs.iter().any(|dir| install_files::write_atomic(dir, &dir.join(BOOK_FILE_NAME), &bytes).is_ok()) {
        plx_base::eventlog::log("calendar: the answers could not be saved");
    }
}

/// Every file this module may have left, for "Delete all local data".
pub(crate) fn files() -> Vec<PathBuf> {
    plx_base::paths::calendar_dirs().iter()
        .flat_map(|dir| [dir.join(BOOK_FILE_NAME), dir.join(format!("{BOOK_FILE_NAME}.tmp"))])
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLOCK: Clock = Clock { unix_s: 1_798_016_400, utc_offset_s: 0 };

    fn who(profile: u32) -> Household {
        Household { profile, servers: vec![ServerId::UNSET], ..Default::default() }
    }

    fn everything(who: Household, failed: bool, owed: bool) -> Landed {
        Landed {
            who, book: Arc::default(), clock: CLOCK, failed,
            what: What::Everything { library: Some(Arc::default()), scanned: true, owed, rows: Vec::new() },
        }
    }

    fn with(landed: Landed) -> CalendarDriver {
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(landed).unwrap();
        CalendarDriver { disabled: false, slot: Some(rx), ..CalendarDriver::disabled() }
    }

    fn now(ms: u32, later_s: i64, open: bool, playing: bool) -> Now {
        Now { ms, clock: Clock { unix_s: CLOCK.unix_s + later_s, ..CLOCK }, open, main_ui: true, playing }
    }

    fn a_show() -> ShowRef { ShowRef { sid: ServerId::UNSET, rk: "7".into() } }

    #[test]
    fn an_answer_is_published_once_and_marks_its_day() {
        let mut driver = with(everything(who(1), false, false));
        driver.land(&who(1));
        assert_eq!((driver.view().status, driver.view().today, driver.view().revision), (Status::Ready, CLOCK.today(), 1));
        driver.land(&who(1));
        assert_eq!(driver.view().revision, 1);
    }

    #[test]
    fn an_empty_list_is_loading_until_every_show_was_asked_about() {
        let mut driver = with(everything(who(1), false, true));
        driver.land(&who(1));
        assert_eq!(driver.view().status, Status::Loading);
        assert!(driver.owed, "the next turn follows");
    }

    #[test]
    fn another_profiles_answer_is_dropped() {
        let mut driver = with(everything(who(1), false, false));
        driver.land(&who(2));
        assert_eq!(driver.view().status, Status::Loading);
        assert!(driver.library.is_none() && driver.built.is_none());
    }

    #[test]
    fn nothing_starts_while_playing_or_before_the_first_wait() {
        let mut driver = CalendarDriver { disabled: false, ..CalendarDriver::disabled() };
        driver.look(&now(0, 0, false, false), who(1));
        driver.look(&now(BOOT_WAIT_MS + 1, 0, true, true), who(1));
        driver.look(&now(BOOT_WAIT_MS + 1, 0, true, false), Household::default());
        assert!(driver.slot.is_none());
    }

    #[test]
    fn a_failure_waits_before_the_next_try() {
        let mut driver = with(everything(who(1), true, false));
        driver.look(&now(BOOT_WAIT_MS, 5, true, false), who(1));
        assert_eq!(driver.view().status, Status::Failed);
        assert!(driver.slot.is_none());
    }

    #[test]
    fn an_open_show_page_ends_the_running_turn() {
        let (_tx, rx) = std::sync::mpsc::channel();
        let mut driver = CalendarDriver { disabled: false, slot: Some(rx), ..CalendarDriver::disabled() };
        driver.look(&now(0, 0, false, false), who(1));
        assert!(!driver.hurry.load(Ordering::Relaxed));
        driver.note_show(Some(a_show()));
        driver.look(&now(500, 0, false, false), who(1));
        assert!(driver.hurry.load(Ordering::Relaxed));
    }

    #[test]
    fn a_shows_answer_is_for_that_show_only_and_stays_under_its_own_calendar() {
        let landed = || Landed {
            who: who(1), book: Arc::default(), clock: CLOCK, failed: false,
            what: What::Show { show: a_show(), rows: Vec::new() },
        };
        let mut driver = with(landed());
        driver.note_show(Some(a_show()));
        driver.land(&who(1));
        assert_eq!(driver.view().show.as_ref().map(|s| s.rk.as_str()), Some("7"));
        driver.note_show(None);
        assert!(driver.view().show.is_some(), "the show's calendar is on top of its page");
        driver.note_show(Some(ShowRef { rk: "8".into(), ..a_show() }));
        assert!(driver.view().show.is_none());
        let mut late = with(landed());
        late.note_show(Some(ShowRef { rk: "8".into(), ..a_show() }));
        late.land(&who(1));
        assert!(late.view().show.is_none() && late.show_at.is_none());
    }

    #[test]
    fn a_disabled_driver_never_looks() {
        assert!(!CalendarDriver::disabled().due(9_999));
    }
}
