//! Runner for the calendar of upcoming episodes ([`plx_data::calendar`]).
//!
//! Once a day one worker downloads the public schedule ([`FEED`]), reduces it and keeps the compact
//! copy on disk; a few times a day, and when the page is opened, it asks every server which shows it
//! holds. What it builds from the two lands on the frame thread as one new [`CalendarView`].
//! Nothing about the viewer leaves the house: the download names no show and no account.
//!
//! One worker at a time. Nothing is downloaded while a film is playing.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, TryRecvError};

use plx_data::calendar::{
    self, CalendarView, Library, LibraryShow, Schedule, Scope, Status, Wished, FEED_BYTE_LIMIT, STORED_BYTE_LIMIT,
};
use plx_plex::plex::ServerId;

use super::install_files;

pub(crate) const FEED: &str = "https://api.tvmaze.com/schedule/full";
pub(crate) const SCHEDULE_FILE_NAME: &str = "calendar.json";
pub(crate) const SCOPE_FILE_NAME: &str = "calendar-scope";
const SCOPE_BYTE_LIMIT: usize = 16;

/// The source publishes a new schedule once a day.
const SCHEDULE_AGE_S: i64 = 20 * 3_600;
/// The libraries are read again this often in the background, and this often for an open page.
const LIBRARY_AGE_S: i64 = 6 * 3_600;
const LIBRARY_AGE_OPEN_S: i64 = 10 * 60;
/// After a failure: the wait in the background, and for an open page.
const RETRY_S: i64 = 15 * 60;
const RETRY_OPEN_S: i64 = 60;
/// The first run waits this long, so a boot's own requests come first; opening the page does not wait.
const BOOT_WAIT_MS: u32 = 20_000;
/// How often the frame looks for something to do.
const LOOK_EVERY_MS: u32 = 500;

const PAGE: i64 = 400;
/// The newest episodes read per library, to know which of the coming days' are already there.
const NEWEST: i64 = 200;

/// What the frame knows, for one look.
pub(crate) struct Now {
    pub ms: u32,
    pub unix_s: i64,
    pub utc_offset_s: i32,
    /// The calendar is the page on screen.
    pub open: bool,
    pub main_ui: bool,
    pub playing: bool,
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
    schedule: Option<Arc<Schedule>>,
    download: bool,
    library: Option<Arc<Library>>,
    scan: bool,
    who: Household,
    dirs: Vec<PathBuf>,
    read_disk: bool,
    unix_s: i64,
    utc_offset_s: i32,
}

struct Landed {
    who: Household,
    schedule: Option<Arc<Schedule>>,
    download_failed: bool,
    library: Option<Arc<Library>>,
    scanned: bool,
    scan_failed: bool,
    scope: Option<Scope>,
    rows: Option<Vec<calendar::Row>>,
    unix_s: i64,
    utc_offset_s: i32,
}

pub(crate) struct CalendarDriver {
    disabled: bool,
    dirs: Vec<PathBuf>,
    slot: Option<Receiver<Landed>>,
    schedule: Option<Arc<Schedule>>,
    library: Option<Arc<Library>>,
    library_at: i64,
    read_disk: bool,
    failed_at: Option<i64>,
    /// The household and the day the published rows were built for.
    built: Option<(Household, i64, i32)>,
    looked_ms: Option<u32>,
    first_ms: Option<u32>,
    scope_chosen: bool,
    view: Arc<CalendarView>,
}

fn day(unix_s: i64, utc_offset_s: i32) -> i64 {
    (unix_s + i64::from(utc_offset_s)).div_euclid(86_400)
}

impl CalendarDriver {
    pub(crate) fn live() -> Self {
        Self { disabled: false, dirs: plx_base::paths::calendar_dirs(), ..Self::disabled() }
    }

    /// Inert, for controlled hosts and tests: no IO, and a page that says it is loading.
    pub(crate) fn disabled() -> Self {
        Self {
            disabled: true, dirs: Vec::new(), slot: None, schedule: None, library: None, library_at: 0,
            read_disk: true, failed_at: None, built: None, looked_ms: None, first_ms: None, scope_chosen: false,
            view: Arc::default(),
        }
    }

    pub(crate) fn view(&self) -> &Arc<CalendarView> { &self.view }

    fn publish(&mut self, change: impl FnOnce(&mut CalendarView)) {
        let mut next = CalendarView::clone(&self.view);
        change(&mut next);
        next.revision += 1;
        self.view = Arc::new(next);
    }

    /// The page's My shows / All shows choice, kept for the next visit.
    pub(crate) fn set_scope(&mut self, scope: Scope) {
        self.scope_chosen = true;
        if self.view.scope == scope { return; }
        self.publish(|view| view.scope = scope);
        if self.disabled { return; }
        let dirs = self.dirs.clone();
        plx_base::task::spawn_small("calendar-scope", move || {
            write_first(&dirs, SCOPE_FILE_NAME, if scope == Scope::All { b"all" } else { b"mine" });
        });
    }

    /// "Delete all local data": forget everything held; the files go with the app's sweep.
    pub(crate) fn erased(&mut self) {
        let revision = self.view.revision + 1;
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

    pub(crate) fn look(&mut self, now: &Now, who: Household) {
        self.land(&who);
        if self.slot.is_some() { return; }
        let first = *self.first_ms.get_or_insert(now.ms);
        if who.servers.is_empty() || !now.main_ui || now.playing { return; }
        if !now.open && now.ms.wrapping_sub(first) < BOOT_WAIT_MS { return; }
        let wait = if now.open { RETRY_OPEN_S } else { RETRY_S };
        if self.failed_at.is_some_and(|at| (0..wait).contains(&(now.unix_s - at))) { return; }

        let old = |at: i64, age: i64| !(0..age).contains(&(now.unix_s - at));
        let same_seat = self.built.as_ref().is_some_and(|(b, ..)| b.profile == who.profile && b.servers == who.servers);
        let download = self.schedule.as_ref().is_none_or(|s| old(s.fetched_at, SCHEDULE_AGE_S));
        let scan = !same_seat || self.library.is_none()
            || old(self.library_at, if now.open { LIBRARY_AGE_OPEN_S } else { LIBRARY_AGE_S });
        let today = day(now.unix_s, now.utc_offset_s);
        let current = self.built.as_ref()
            .is_some_and(|(b, at, offset)| *b == who && *at == today && *offset == now.utc_offset_s);
        if !download && !scan && current { return; }

        let job = Job {
            schedule: self.schedule.clone(), download,
            library: self.library.clone().filter(|_| same_seat), scan,
            who, dirs: self.dirs.clone(), read_disk: self.read_disk,
            unix_s: now.unix_s, utc_offset_s: now.utc_offset_s,
        };
        let (tx, rx) = std::sync::mpsc::channel();
        if plx_base::task::spawn_small("calendar", move || {
            let _ = tx.send(run(job));
            plx_machine::present::wake_from_worker();
        }) {
            self.slot = Some(rx);
        } else {
            self.failed_at = Some(now.unix_s);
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
        self.schedule = landed.schedule;
        if !self.scope_chosen {
            if let Some(scope) = landed.scope.filter(|s| *s != self.view.scope) {
                self.publish(|view| view.scope = scope);
            }
        }
        self.failed_at = (landed.download_failed || landed.scan_failed).then_some(landed.unix_s);
        // The profile or the servers changed while the worker ran: its answer is somebody else's.
        if landed.who.profile != who.profile || landed.who.servers != who.servers {
            self.library = None;
            self.built = None;
            self.publish(|view| { view.rows = Arc::default(); view.status = Status::Loading; });
            return;
        }
        self.library = landed.library;
        if landed.scanned { self.library_at = landed.unix_s; }
        match landed.rows {
            Some(rows) => {
                let today = day(landed.unix_s, landed.utc_offset_s);
                let art_server = landed.who.art_server;
                self.built = Some((landed.who, today, landed.utc_offset_s));
                self.publish(|view| {
                    view.status = Status::Ready;
                    view.today = today;
                    view.utc_offset_s = landed.utc_offset_s;
                    view.art_server = art_server;
                    view.rows = Arc::new(rows);
                });
            }
            None => self.publish(|view| {
                view.status = Status::Failed;
                view.rows = Arc::default();
            }),
        }
    }
}

fn run(job: Job) -> Landed {
    plx_base::eventlog::log(&format!("calendar: refresh download={} scan={}", job.download, job.scan));
    let mut schedule = job.schedule;
    let mut scope = None;
    if job.read_disk {
        schedule = schedule.or_else(|| read_schedule(&job.dirs).map(Arc::new));
        scope = read_scope(&job.dirs);
    }
    // A copy just read from disk may be today's already.
    let fresh = schedule.as_ref().is_some_and(|s| (0..SCHEDULE_AGE_S).contains(&(job.unix_s - s.fetched_at)));
    let mut download_failed = false;
    if job.download && !fresh {
        match download(job.unix_s) {
            Some(new) => {
                write_first(&job.dirs, SCHEDULE_FILE_NAME, &new.to_json());
                schedule = Some(Arc::new(new));
            }
            None => download_failed = true,
        }
    }
    let mut library = job.library;
    let mut scan_failed = false;
    if job.scan {
        match scan(&job.who.servers) {
            Some(new) => library = Some(Arc::new(new)),
            None => scan_failed = true,
        }
    }
    let rows = match (&schedule, &library) {
        (Some(schedule), Some(library)) =>
            Some(calendar::build(schedule, library, &job.who.wished, job.unix_s, job.utc_offset_s)),
        _ => None,
    };
    plx_base::eventlog::log(&format!(
        "calendar: schedule={} download={} shows={} rows={}",
        schedule.as_ref().map_or(0, |s| s.airings.len()),
        if !job.download || fresh { "kept" } else if download_failed { "failed" } else { "new" },
        library.as_ref().map_or(0, |l| l.shows.len()),
        rows.as_ref().map_or(0, Vec::len),
    ));
    Landed {
        who: job.who, schedule, download_failed, library, scanned: job.scan && !scan_failed, scan_failed, scope, rows,
        unix_s: job.unix_s, utc_offset_s: job.utc_offset_s,
    }
}

fn download(unix_s: i64) -> Option<Schedule> {
    match plx_net::net::https_get_public_bulk(FEED, FEED_BYTE_LIMIT) {
        Ok(reply) if reply.status == 200 => Schedule::parse(&reply.body, unix_s),
        Ok(reply) => {
            plx_base::eventlog::log(&format!("calendar: the schedule answered status={}", reply.status));
            None
        }
        Err(failure) => {
            plx_base::eventlog::log(&format!("calendar: the schedule did not arrive cause={:?}", failure.cause));
            None
        }
    }
}

/// Every show of every server that answers. `None`: none did.
fn scan(servers: &[ServerId]) -> Option<Library> {
    let mut out = Library::default();
    let mut answered = false;
    for &sid in servers {
        let Some(client) = plx_plex::plex::client_for(sid) else { continue };
        let Some(sections) = client.sections() else { continue };
        answered = true;
        for section in sections.directory.iter().filter(|d| d.kind == "show") {
            let Ok(section_key) = section.key.parse::<i64>() else { continue };
            scan_section(client, sid, section_key, &mut out);
        }
    }
    answered.then_some(out)
}

fn scan_section(client: &plx_plex::plex::Client, sid: ServerId, section_key: i64, out: &mut Library) {
    let pair = |k: &str, v: &str| (k.to_owned(), v.to_owned());
    let shows = [pair("type", "2"), pair("includeGuids", "1")];
    let mut start = 0;
    loop {
        let query = plx_plex::plex::SectionQuery {
            section_key, sort: "titleSort", filters: &shows, start, size: PAGE, include_meta: false,
        };
        let Some(page) = client.section_items_query(&query) else { return };
        let got = page.metadata.len() as i64;
        for item in page.metadata {
            let ids = plx_plex::plex::CatalogIds::of(&item);
            out.shows.push(LibraryShow {
                sid,
                tvdb: ids.tvdb,
                imdb: ids.imdb,
                year: i32::try_from(item.year).unwrap_or(0),
                watching: item.viewed_leaf_count > 0,
                rk: item.rating_key,
                guid: item.guid,
                title: item.title,
                thumb: item.thumb,
            });
        }
        start += got;
        if got < PAGE { break; }
    }
    let episodes = [pair("type", "4")];
    let query = plx_plex::plex::SectionQuery {
        section_key, sort: "originallyAvailableAt:desc", filters: &episodes, start: 0, size: NEWEST, include_meta: false,
    };
    for item in client.section_items_query(&query).map(|page| page.metadata).unwrap_or_default() {
        let number = |n: i64| i32::try_from(n).unwrap_or(0);
        out.held.insert((sid, item.grandparent_rating_key, number(item.parent_index.unwrap_or(0)), number(item.index)));
    }
}

fn read_first<T>(dirs: &[PathBuf], name: &str, limit: usize, read: impl Fn(&[u8]) -> Option<T>) -> Option<T> {
    dirs.iter().find_map(|dir: &PathBuf| {
        let path: &Path = &dir.join(name);
        read(&install_files::read_bounded(dir, path, false, limit).ok()?)
    })
}

fn read_schedule(dirs: &[PathBuf]) -> Option<Schedule> {
    read_first(dirs, SCHEDULE_FILE_NAME, STORED_BYTE_LIMIT, Schedule::from_json)
}

fn read_scope(dirs: &[PathBuf]) -> Option<Scope> {
    read_first(dirs, SCOPE_FILE_NAME, SCOPE_BYTE_LIMIT, |bytes| match bytes {
        b"all" => Some(Scope::All),
        b"mine" => Some(Scope::Mine),
        _ => None,
    })
}

fn write_first(dirs: &[PathBuf], name: &str, bytes: &[u8]) {
    if !dirs.iter().any(|dir| install_files::write_atomic(dir, &dir.join(name), bytes).is_ok()) {
        plx_base::eventlog::log(&format!("calendar: {name} could not be saved"));
    }
}

/// Every file this module may have left, for "Delete all local data".
pub(crate) fn files() -> Vec<PathBuf> {
    plx_base::paths::calendar_dirs().iter()
        .flat_map(|dir| [SCHEDULE_FILE_NAME, SCOPE_FILE_NAME].into_iter()
            .flat_map(|name| [dir.join(name), dir.join(format!("{name}.tmp"))]))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_798_016_400;

    fn who(profile: u32) -> Household {
        Household { profile, servers: vec![ServerId::UNSET], ..Default::default() }
    }

    fn landed(who: Household, rows: Option<Vec<calendar::Row>>) -> Landed {
        Landed {
            who, schedule: Some(Arc::default()), download_failed: false, library: Some(Arc::default()),
            scanned: true, scan_failed: false, scope: None, rows, unix_s: NOW, utc_offset_s: 0,
        }
    }

    fn with(landed: Landed) -> CalendarDriver {
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(landed).unwrap();
        CalendarDriver { disabled: false, slot: Some(rx), ..CalendarDriver::disabled() }
    }

    #[test]
    fn an_answer_is_published_once_and_marks_its_day() {
        let mut driver = with(landed(who(1), Some(Vec::new())));
        driver.land(&who(1));
        assert_eq!((driver.view().status, driver.view().today, driver.view().revision), (Status::Ready, NOW / 86_400, 1));
        driver.land(&who(1));
        assert_eq!(driver.view().revision, 1);
    }

    #[test]
    fn another_profiles_answer_is_dropped() {
        let mut driver = with(landed(who(1), Some(Vec::new())));
        driver.land(&who(2));
        assert_eq!(driver.view().status, Status::Loading);
        assert!(driver.library.is_none() && driver.schedule.is_some(), "the public schedule is nobody's");
    }

    #[test]
    fn nothing_starts_while_playing_or_before_the_first_wait() {
        let mut driver = CalendarDriver { disabled: false, ..CalendarDriver::disabled() };
        let now = |ms, open, playing| Now { ms, unix_s: NOW, utc_offset_s: 0, open, main_ui: true, playing };
        driver.look(&now(0, false, false), who(1));
        driver.look(&now(BOOT_WAIT_MS + 1, true, true), who(1));
        driver.look(&now(BOOT_WAIT_MS + 1, true, false), Household::default());
        assert!(driver.slot.is_none());
    }

    #[test]
    fn a_failure_waits_before_the_next_try() {
        let mut driver = with(Landed { download_failed: true, ..landed(who(1), None) });
        driver.schedule = None;
        driver.look(&Now { ms: BOOT_WAIT_MS, unix_s: NOW + 5, utc_offset_s: 0, open: true, main_ui: true, playing: false }, who(1));
        assert_eq!(driver.view().status, Status::Failed);
        assert!(driver.slot.is_none());
    }

    #[test]
    fn the_scope_the_viewer_picks_wins_over_the_saved_one() {
        let mut driver = with(Landed { scope: Some(Scope::Mine), ..landed(who(1), Some(Vec::new())) });
        driver.disabled = true;
        driver.set_scope(Scope::All);
        driver.land(&who(1));
        assert_eq!(driver.view().scope, Scope::All);
    }

    #[test]
    fn a_disabled_driver_never_looks() {
        assert!(!CalendarDriver::disabled().due(9_999));
    }
}
