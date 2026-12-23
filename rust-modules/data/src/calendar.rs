//! The calendar of upcoming episodes: what the public TV database said about each of the viewer's
//! shows, and the pure step from that to the lines the pages draw.
//!
//! No IO and no clock here. `app::adapters::calendar` asks TVmaze about one show at a time ([`Want`]
//! says what to ask, [`Entry`] keeps the answer) and hands this module the shows, the day and the
//! zone; the pages read the published [`CalendarView`]. The data is TVmaze's (CC BY-SA: the pages
//! credit it).
//!
//! A show is found by its TheTVDB id, then its IMDb id, and only then by its name AND year. An
//! answer that is not certain is no answer: a wrong date is worse than a missing one.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use plx_plex::plex::ServerId;
use serde::{Deserialize, Serialize};

/// The days the calendar page lists, today included. A show's own page lists every announced episode.
pub const HORIZON_DAYS: i64 = 30;
/// The largest answer accepted about one show: a daily programme's whole episode list is a few MB.
pub const ANSWER_BYTE_LIMIT: usize = 8 * 1024 * 1024;
/// The largest book accepted from disk.
pub const STORED_BYTE_LIMIT: usize = 8 * 1024 * 1024;
const STORED_VERSION: u32 = 2;
const DAY_S: i64 = 86_400;
const API: &str = "https://api.tvmaze.com";

/// How long an answer stands: for a show still being made, one that has ended, and one not found.
const RUNNING_AGE_S: i64 = 7 * DAY_S;
const ENDED_AGE_S: i64 = 60 * DAY_S;
const UNKNOWN_AGE_S: i64 = 30 * DAY_S;
/// The same for a show whose page is open.
const OPEN_AGE_S: i64 = DAY_S;
/// An answer nobody has asked about for this long is dropped.
const FORGET_AGE_S: i64 = 120 * DAY_S;

/// One show as the database knows it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct AirShow {
    pub id: u32,
    pub name: String,
    /// The year it premiered; 0 when unknown.
    pub year: i32,
    pub tvdb: String,
    pub imdb: String,
    /// The network or streaming service, empty when none is named.
    pub channel: String,
    pub ended: bool,
}

/// One episode still to air.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Airing {
    pub season: i32,
    /// 0 for a special that has no number.
    pub number: i32,
    pub title: String,
    /// The instant it airs in Unix seconds; 0 when only the day is known (most streaming releases).
    pub at: i64,
    /// The day it airs where its channel is, in days since 1970-01-01.
    pub day: i64,
}

/// What the database answered about one show.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    pub asked_at: i64,
    /// `None`: the database has no show that is certainly this one.
    pub show: Option<AirShow>,
    pub airings: Vec<Airing>,
}

impl Entry {
    /// Is it time to ask again? The ages differ a little by show, so a first run's shows do not all
    /// come due in the same hour.
    fn stale(&self, now: i64, open: bool) -> bool {
        let age = match &self.show {
            None => UNKNOWN_AGE_S,
            Some(show) if show.ended => ENDED_AGE_S,
            Some(_) if open => OPEN_AGE_S,
            Some(show) => RUNNING_AGE_S + i64::from(show.id % 48) * 3_600,
        };
        !(0..age).contains(&(now - self.asked_at))
    }
}

/// Every answer kept, by [`Want::key`].
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Book {
    version: u32,
    pub entries: BTreeMap<String, Entry>,
}

impl Book {
    pub fn to_json(&self) -> Vec<u8> {
        serde_json::to_vec(self).unwrap_or_default()
    }

    /// The copy from disk; `None` for a damaged one, or another version's.
    pub fn from_json(bytes: &[u8]) -> Option<Self> {
        serde_json::from_slice::<Self>(bytes).ok().filter(|book| book.version == STORED_VERSION)
    }

    pub fn get(&self, want: &Want) -> Option<&Entry> {
        self.entries.get(&want.key()?)
    }

    /// Must this show be asked about? `open`: its own page is on screen.
    pub fn owes(&self, want: &Want, now: i64, open: bool) -> bool {
        want.key().is_some_and(|key| self.entries.get(&key).is_none_or(|entry| entry.stale(now, open)))
    }

    /// Keep one answer, and drop what has not been asked about in months.
    pub fn put(&mut self, want: &Want, mut entry: Entry) {
        let Some(key) = want.key() else { return };
        self.version = STORED_VERSION;
        let now = entry.asked_at;
        // An episode is no longer "next" once it has aired, but its day is not over: keep today's.
        if let (true, Some(old)) = (entry.airings.is_empty(), self.entries.get(&key)) {
            entry.airings = old.airings.iter().filter(|a| a.day >= now.div_euclid(DAY_S) - 1 && a.day <= now.div_euclid(DAY_S))
                .cloned().collect();
        }
        self.entries.retain(|_, old| now - old.asked_at < FORGET_AGE_S);
        self.entries.insert(key, entry);
    }
}

/// What identifies one of the viewer's shows to the database.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Want {
    pub tvdb: Option<String>,
    pub imdb: Option<String>,
    pub title: String,
    pub year: i32,
}

/// One question about a show: where to ask, and how to read the answer.
#[derive(Clone, Debug, PartialEq)]
pub enum Ask {
    /// Answers the show itself.
    Show(String),
    /// Answers a list of shows with a similar name.
    Named(String),
}

impl Ask {
    pub fn url(&self) -> &str {
        match self { Ask::Show(url) | Ask::Named(url) => url }
    }
}

impl Want {
    /// `None` for a show nothing certain can be asked about.
    pub fn key(&self) -> Option<String> {
        if let Some(id) = &self.tvdb { return Some(format!("tvdb:{id}")); }
        if let Some(id) = &self.imdb { return Some(format!("imdb:{id}")); }
        let name = plain_name(&self.title);
        (!name.is_empty() && self.year != 0).then(|| format!("name:{name}:{}", self.year))
    }

    /// What to ask, in order, until one answer is certain. A show found before is asked for by its number.
    pub fn asks(&self, known: Option<&Entry>) -> Vec<Ask> {
        if let Some(show) = known.and_then(|entry| entry.show.as_ref()) {
            return vec![Ask::Show(format!("{API}/shows/{}", show.id))];
        }
        let mut out = Vec::new();
        if let Some(id) = &self.tvdb { out.push(Ask::Show(format!("{API}/lookup/shows?thetvdb={}", percent(id)))); }
        if let Some(id) = &self.imdb { out.push(Ask::Show(format!("{API}/lookup/shows?imdb={}", percent(id)))); }
        if !plain_name(&self.title).is_empty() && self.year != 0 {
            out.push(Ask::Named(format!("{API}/search/shows?q={}", percent(without_year(&self.title)))));
        }
        out
    }

    /// The show an answer names, and whether it has an episode announced. `None`: not certainly this one.
    pub fn read(&self, ask: &Ask, body: &[u8]) -> Option<(AirShow, bool)> {
        match ask {
            Ask::Show(_) => serde_json::from_slice::<WireShow>(body).ok()?.reduce(),
            Ask::Named(_) => {
                let found: Vec<WireFound> = serde_json::from_slice(body).ok()?;
                let near: Vec<_> = found.into_iter().filter_map(|f| f.show?.reduce()).filter(|(show, _)| self.is_named(show)).collect();
                // The two sources can disagree on the year by one; the same year wins over a near one.
                let same: Vec<_> = near.iter().filter(|(show, _)| show.year == self.year).cloned().collect();
                let mut best = if same.is_empty() { near } else { same };
                if best.len() == 1 { best.pop() } else { None }
            }
        }
    }

    fn is_named(&self, show: &AirShow) -> bool {
        let differs = |mine: &Option<String>, theirs: &str| mine.as_ref().is_some_and(|m| !theirs.is_empty() && m != theirs);
        plain_name(&show.name) == plain_name(&self.title)
            && show.year != 0 && self.year != 0 && (show.year - self.year).abs() <= 1
            && !differs(&self.tvdb, &show.tvdb) && !differs(&self.imdb, &show.imdb)
    }
}

/// Where a show's episodes are listed.
pub fn episodes_url(show: &AirShow) -> String {
    format!("{API}/shows/{}/episodes?specials=1", show.id)
}

fn percent(text: &str) -> String {
    text.bytes().map(|b| match b {
        b'0'..=b'9' | b'a'..=b'z' | b'A'..=b'Z' | b'-' | b'_' | b'.' | b'~' => char::from(b).to_string(),
        _ => format!("%{b:02X}"),
    }).collect()
}

#[derive(Deserialize)]
struct WireEpisode {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    season: Option<i32>,
    #[serde(default)]
    number: Option<i32>,
    #[serde(default)]
    airdate: Option<String>,
    #[serde(default)]
    airtime: Option<String>,
    #[serde(default)]
    airstamp: Option<String>,
}

#[derive(Deserialize)]
struct WireFound {
    #[serde(default)]
    show: Option<WireShow>,
}

#[derive(Deserialize)]
struct WireShow {
    id: u32,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    premiered: Option<String>,
    #[serde(default)]
    network: Option<WireChannel>,
    #[serde(rename = "webChannel", default)]
    web_channel: Option<WireChannel>,
    #[serde(default)]
    externals: Option<WireExternals>,
    #[serde(rename = "_links", default)]
    links: Option<WireLinks>,
}

#[derive(Deserialize)]
struct WireChannel {
    #[serde(default)]
    name: Option<String>,
}

#[derive(Deserialize)]
struct WireExternals {
    #[serde(default)]
    thetvdb: Option<u64>,
    #[serde(default)]
    imdb: Option<String>,
}

#[derive(Deserialize)]
struct WireLinks {
    #[serde(default)]
    nextepisode: Option<serde::de::IgnoredAny>,
}

impl WireShow {
    fn reduce(self) -> Option<(AirShow, bool)> {
        let next = self.links.is_some_and(|l| l.nextepisode.is_some());
        let externals = self.externals;
        let show = AirShow {
            id: self.id,
            name: self.name.filter(|n| !n.is_empty())?,
            year: self.premiered.as_deref().and_then(|p| p.get(..4)?.parse().ok()).unwrap_or(0),
            tvdb: externals.as_ref().and_then(|e| e.thetvdb).map(|id| id.to_string()).unwrap_or_default(),
            imdb: externals.and_then(|e| e.imdb).unwrap_or_default(),
            channel: self.network.or(self.web_channel).and_then(|c| c.name).unwrap_or_default(),
            ended: self.status.as_deref() == Some("Ended") && !next,
        };
        Some((show, next))
    }
}

/// `YYYY-MM-DD` (anything after it is ignored) as days since 1970-01-01.
fn day_of(date: &str) -> Option<i64> {
    let mut parts = date.get(..10)?.split('-');
    let year: i32 = parts.next()?.parse().ok()?;
    let month: i32 = parts.next()?.parse().ok()?;
    let day: i32 = parts.next()?.parse().ok()?;
    ((1..=12).contains(&month) && (1..=31).contains(&day))
        .then(|| crate::browse::bands::days_from_civil([year, month, day]))
}

/// An RFC 3339 instant (`2026-12-26T01:00:00+00:00`) in Unix seconds.
fn instant_of(stamp: &str) -> Option<i64> {
    let day = day_of(stamp)?;
    let two = |at: usize| stamp.get(at..at + 2)?.parse::<i64>().ok();
    let local = day * DAY_S + two(11)? * 3_600 + two(14)? * 60 + two(17)?;
    let zone = stamp.get(19..)?;
    let zone = &zone[zone.find(['Z', '+', '-'])?..];
    if zone.starts_with('Z') {
        return Some(local);
    }
    let part = |at: usize| zone.get(at..at + 2)?.parse::<i64>().ok();
    let offset = part(1)? * 3_600 + part(4)? * 60;
    Some(if zone.starts_with('-') { local + offset } else { local - offset })
}

/// The coming episodes of one show's episode list. `None`: not an episode list.
///
/// Read one episode at a time ([`Reduce`]): the whole list as values would be several times its size,
/// on a television with little memory to spare.
pub fn read_airings(body: &[u8], now: i64) -> Option<Vec<Airing>> {
    use serde::Deserializer;
    serde_json::Deserializer::from_slice(body).deserialize_seq(Reduce { today: now.div_euclid(DAY_S) }).ok()
}

struct Reduce {
    today: i64,
}

impl<'de> serde::de::Visitor<'de> for Reduce {
    type Value = Vec<Airing>;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a list of episodes")
    }

    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let mut out = Vec::new();
        while let Some(episode) = seq.next_element::<WireEpisode>()? {
            // A day early: the viewer's day can still be the channel's yesterday.
            let Some(day) = episode.airdate.as_deref().and_then(day_of).filter(|day| *day >= self.today - 1) else { continue };
            let timed = episode.airtime.is_some_and(|t| !t.is_empty());
            out.push(Airing {
                season: episode.season.unwrap_or(0),
                number: episode.number.unwrap_or(0),
                title: episode.name.unwrap_or_default(),
                at: episode.airstamp.as_deref().filter(|_| timed).and_then(instant_of).unwrap_or(0),
                day,
            });
        }
        Ok(out)
    }
}

/// A show on one of the viewer's servers.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LibraryShow {
    pub sid: ServerId,
    pub rk: String,
    /// `plex://show/…`, what a Watchlist row is matched to it by.
    pub guid: String,
    pub thumb: String,
    pub want: Want,
}

/// Episodes already on the servers: `(server, show, season, episode)`.
pub type Held = HashSet<(ServerId, String, i32, i32)>;

/// A show on the viewer's Watchlist.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Wished {
    pub guid: String,
    pub hex: [u8; 12],
    pub title: String,
    pub year: i32,
    pub thumb: String,
}

impl Wished {
    pub fn want(&self) -> Want {
        Want { tvdb: None, imdb: None, title: self.title.clone(), year: self.year }
    }
}

/// What OK on a row opens.
#[derive(Clone, Debug, PartialEq)]
pub enum Target {
    Library { sid: ServerId, rk: String },
    /// The catalog page of a Watchlist title the viewer has not started.
    Catalog { hex: [u8; 12] },
}

/// One line of the calendar.
#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    /// The viewer's own day, in days since 1970-01-01.
    pub day: i64,
    /// Unix seconds, 0 when only the day is known.
    pub at: i64,
    pub show: String,
    pub season: i32,
    pub number: i32,
    /// The last episode of a batch released together; equal to `number` for a single one.
    pub last: i32,
    /// The episode's title, empty for a batch.
    pub episode: String,
    pub channel: String,
    pub thumb: String,
    pub target: Target,
    /// Its time has come, so a server can have it.
    pub aired: bool,
    /// Aired, and already on one of the viewer's servers.
    pub on_plex: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Status {
    #[default]
    Loading,
    Ready,
    /// Neither the database nor a server answered, and there is nothing older to show.
    Failed,
}

/// The upcoming episodes of the one show whose page is open.
#[derive(Clone, Debug, PartialEq)]
pub struct ShowView {
    pub sid: ServerId,
    pub rk: String,
    pub rows: Vec<Row>,
}

/// What the screens read.
#[derive(Clone, Debug, Default)]
pub struct CalendarView {
    /// Moves whenever anything below does; the view's whole identity.
    pub revision: u64,
    pub status: Status,
    /// The viewer's day, in days since 1970-01-01.
    pub today: i64,
    pub utc_offset_s: i32,
    /// The server that fetches a Watchlist-only title's poster.
    pub art_server: ServerId,
    /// The next [`HORIZON_DAYS`] of the shows the viewer watches or has on the Watchlist.
    pub rows: Arc<Vec<Row>>,
    pub show: Option<Arc<ShowView>>,
}

impl PartialEq for CalendarView {
    fn eq(&self, other: &Self) -> bool {
        self.revision == other.revision
    }
}

impl CalendarView {
    /// Every announced episode of a show whose page is open; empty until they are known.
    pub fn upcoming(&self, sid: ServerId, rk: &str) -> &[Row] {
        self.show.as_ref().filter(|s| s.sid == sid && s.rk == rk).map_or(&[], |s| &s.rows)
    }
}

/// A name as it is compared: letters and digits only, without a trailing `(2019)`.
fn plain_name(name: &str) -> String {
    without_year(name).chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect()
}

fn without_year(name: &str) -> &str {
    let name = name.trim();
    match name.rfind('(') {
        Some(at) if name.ends_with(')') && name[at + 1..name.len() - 1].bytes().all(|b| b.is_ascii_digit()) => name[..at].trim_end(),
        _ => name,
    }
}

/// The clock a list is built for.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Clock {
    pub unix_s: i64,
    pub utc_offset_s: i32,
}

impl Clock {
    pub fn today(self) -> i64 {
        (self.unix_s + i64::from(self.utc_offset_s)).div_euclid(DAY_S)
    }
}

/// One show's lines, from today for `days` days (`None`: all that is announced), in airing order.
fn show_rows(entry: &Entry, copies: &[&LibraryShow], held: &Held, clock: Clock, days: Option<i64>, line: impl Fn() -> (String, String, Target)) -> Vec<Row> {
    let Some(show) = &entry.show else { return Vec::new() };
    let today = clock.today();
    let mut seen: HashSet<(i32, i32)> = HashSet::new();
    let mut rows: Vec<Row> = Vec::new();
    for airing in &entry.airings {
        let day = if airing.at > 0 { (airing.at + i64::from(clock.utc_offset_s)).div_euclid(DAY_S) } else { airing.day };
        if day < today || days.is_some_and(|days| day >= today + days) { continue; }
        if airing.number > 0 && !seen.insert((airing.season, airing.number)) { continue; }
        let (title, thumb, target) = line();
        // A server can hold a stand-in for an episode still to come: before its time it is not there.
        let aired = if airing.at > 0 { airing.at <= clock.unix_s } else { day <= today };
        rows.push(Row {
            day, at: airing.at, show: title, season: airing.season, number: airing.number, last: airing.number,
            episode: airing.title.clone(), channel: show.channel.clone(), thumb, target, aired,
            on_plex: aired && copies.iter().any(|c| held.contains(&(c.sid, c.rk.clone(), airing.season, airing.number))),
        });
    }
    rows.sort_by_key(|r| (r.day, order(r), r.season, r.number));
    // A season released at once is one line, not ten.
    let mut out: Vec<Row> = Vec::with_capacity(rows.len());
    for row in rows {
        if let Some(last) = out.last_mut() {
            if last.day == row.day && last.season == row.season && last.on_plex == row.on_plex
                && last.number > 0 && row.number == last.last + 1
            {
                last.last = row.number;
                last.episode.clear();
                continue;
            }
        }
        out.push(row);
    }
    out
}

/// An unknown time sorts after the known ones of its day.
fn order(row: &Row) -> i64 {
    if row.at > 0 { row.at } else { i64::MAX }
}

/// The calendar page: the coming days of every show the viewer watches (`library`, the most recently
/// watched first) or has on the Watchlist.
pub fn build(book: &Book, library: &[LibraryShow], wished: &[Wished], held: &Held, clock: Clock) -> Vec<Row> {
    struct Followed<'a> { entry: &'a Entry, copies: Vec<&'a LibraryShow>, wish: Option<&'a Wished> }
    // By the database's own number: two servers' copies, and a Watchlist title, can be one show.
    let mut followed: HashMap<u32, Followed<'_>> = HashMap::new();
    for show in library {
        let Some((entry, air)) = book.get(&show.want).and_then(|e| Some((e, e.show.as_ref()?))) else { continue };
        followed.entry(air.id).or_insert(Followed { entry, copies: Vec::new(), wish: None }).copies.push(show);
    }
    for wish in wished {
        if in_library(library, wish) { continue; }
        let Some((entry, air)) = book.get(&wish.want()).and_then(|e| Some((e, e.show.as_ref()?))) else { continue };
        followed.entry(air.id).or_insert(Followed { entry, copies: Vec::new(), wish: Some(wish) });
    }
    let mut rows: Vec<(u32, Row)> = Vec::new();
    for (id, who) in &followed {
        let line = || match (who.copies.first(), who.wish) {
            (Some(c), _) => (c.want.title.clone(), c.thumb.clone(), Target::Library { sid: c.sid, rk: c.rk.clone() }),
            (None, Some(w)) => (w.title.clone(), w.thumb.clone(), Target::Catalog { hex: w.hex }),
            (None, None) => unreachable!("a followed show has a copy or a wish"),
        };
        rows.extend(show_rows(who.entry, &who.copies, held, clock, Some(HORIZON_DAYS), line).into_iter().map(|row| (*id, row)));
    }
    rows.sort_by(|(a_id, a), (b_id, b)| {
        (a.day, order(a)).cmp(&(b.day, order(b))).then_with(|| a.show.cmp(&b.show)).then(a_id.cmp(b_id))
            .then((a.season, a.number).cmp(&(b.season, b.number)))
    });
    rows.into_iter().map(|(_, row)| row).collect()
}

/// Every announced episode of one show.
pub fn build_show(book: &Book, show: &LibraryShow, held: &Held, clock: Clock) -> Vec<Row> {
    let Some(entry) = book.get(&show.want) else { return Vec::new() };
    show_rows(entry, &[show], held, clock, None,
        || (show.want.title.clone(), show.thumb.clone(), Target::Library { sid: show.sid, rk: show.rk.clone() }))
}

fn in_library(library: &[LibraryShow], wish: &Wished) -> bool {
    !wish.guid.is_empty() && library.iter().any(|show| show.guid == wish.guid)
}

/// Everything the calendar page needs an answer about, the most recently watched first.
pub fn wants(library: &[LibraryShow], wished: &[Wished]) -> Vec<Want> {
    let mut seen = HashSet::new();
    library.iter().map(|show| show.want.clone())
        .chain(wished.iter().filter(|wish| !in_library(library, wish)).map(Wished::want))
        .filter(|want| want.key().is_some_and(|key| seen.insert(key)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 2026-12-23 09:00 UTC, noon in Riyadh.
    const NOW: i64 = 1_798_016_400;
    const RIYADH: Clock = Clock { unix_s: NOW, utc_offset_s: 3 * 3_600 };

    fn wire_show(id: u32, name: &str, tvdb: &str, next: bool) -> String {
        let next = if next { r#","nextepisode":{"href":"x","name":"y"}"# } else { "" };
        format!(r#"{{"id":{id},"name":"{name}","status":"Running","premiered":"2024-05-01","network":null,"webChannel":{{"name":"HBO"}},"externals":{{"tvrage":null,"thetvdb":{tvdb},"imdb":null}},"image":null,"_links":{{"self":{{"href":"x"}}{next}}}}}"#)
    }

    /// `(date, time, stamp, season, number)`.
    type Ep<'a> = (&'a str, &'a str, &'a str, i32, i32);

    fn airings(episodes: &[Ep<'_>]) -> Vec<Airing> {
        let json: Vec<String> = episodes.iter().map(|(date, time, stamp, season, number)| format!(
            r#"{{"id":1,"name":"Ep {number}","season":{season},"number":{number},"type":"regular","airdate":"{date}","airtime":"{time}","airstamp":"{stamp}","rating":{{"average":null}},"image":null}}"#
        )).collect();
        read_airings(format!("[{}]", json.join(",")).as_bytes(), NOW).expect("a list")
    }

    fn want(title: &str, tvdb: Option<&str>) -> Want {
        Want { tvdb: tvdb.map(Into::into), imdb: None, title: title.into(), year: 2024 }
    }

    fn show(rk: &str, title: &str, tvdb: Option<&str>) -> LibraryShow {
        LibraryShow { sid: ServerId::UNSET, rk: rk.into(), want: want(title, tvdb), ..Default::default() }
    }

    fn book(shows: &[(u32, Want, &[Ep<'_>])]) -> Book {
        let mut book = Book::default();
        for (id, want, episodes) in shows {
            let air = AirShow { id: *id, name: want.title.clone(), channel: "HBO".into(), ..Default::default() };
            book.put(want, Entry { asked_at: NOW, show: Some(air), airings: airings(episodes) });
        }
        book
    }

    #[test]
    fn the_test_clock_is_the_day_it_says() {
        assert_eq!(crate::watchlist::ymd_of_unix_days(NOW.div_euclid(DAY_S)), "2026-12-23");
        assert_eq!(day_of("2026-12-23"), Some(NOW.div_euclid(DAY_S)));
    }

    #[test]
    fn an_airstamp_is_read_in_its_own_zone() {
        let utc = instant_of("2026-12-23T09:00:00+00:00");
        assert_eq!(utc, Some(NOW));
        assert_eq!(instant_of("2026-12-23T04:00:00-05:00"), utc);
        assert_eq!(instant_of("2026-12-23T12:00:00.000+03:00"), utc);
        assert_eq!(instant_of("2026-12-23T09:00:00Z"), utc);
        assert_eq!(instant_of("2026-12-23"), None);
        assert_eq!(day_of("soon"), None);
    }

    #[test]
    fn an_evening_episode_abroad_falls_on_the_viewers_own_day() {
        // 21:00 in New York on the 26th is 05:00 in Riyadh on the 27th.
        let dune = show("1", "Dune", Some("11"));
        let b = book(&[(7, dune.want.clone(), &[("2026-12-26", "21:00", "2026-12-27T02:00:00+00:00", 2, 5)])]);
        let rows = build(&b, &[dune], &[], &Held::new(), RIYADH);
        assert_eq!(rows.len(), 1);
        assert_eq!(crate::watchlist::ymd_of_unix_days(rows[0].day), "2026-12-27");
        assert_eq!((rows[0].season, rows[0].number, rows[0].channel.as_str()), (2, 5, "HBO"));
    }

    #[test]
    fn a_release_without_a_time_keeps_its_day_and_no_clock() {
        let dune = show("1", "Dune", Some("11"));
        let b = book(&[(7, dune.want.clone(), &[("2026-12-26", "", "2026-12-26T12:00:00+00:00", 1, 1)])]);
        let rows = build(&b, &[dune], &[], &Held::new(), Clock { unix_s: NOW, utc_offset_s: 14 * 3_600 });
        assert_eq!((rows[0].at, crate::watchlist::ymd_of_unix_days(rows[0].day).as_str()), (0, "2026-12-26"));
    }

    #[test]
    fn the_calendar_lists_thirty_days_and_a_show_lists_everything() {
        let days = [("2026-12-20", "", "", 1, 1), ("2026-12-23", "", "", 1, 2), ("2027-01-21", "", "", 1, 4), ("2027-05-22", "", "", 1, 6)];
        let dune = show("1", "Dune", Some("11"));
        let b = book(&[(7, dune.want.clone(), &days)]);
        let numbers = |rows: Vec<Row>| rows.iter().map(|r| r.number).collect::<Vec<_>>();
        assert_eq!(numbers(build(&b, &[dune.clone()], &[], &Held::new(), RIYADH)), [2, 4]);
        assert_eq!(numbers(build_show(&b, &dune, &Held::new(), RIYADH)), [2, 4, 6]);
    }

    #[test]
    fn ids_are_asked_first_and_a_known_show_by_its_number() {
        let w = Want { imdb: Some("tt1".into()), ..want("Dark & Co (2024)", Some("22")) };
        let urls = |known| w.asks(known).iter().map(|a| a.url().trim_start_matches(API).to_owned()).collect::<Vec<_>>();
        assert_eq!(urls(None), ["/lookup/shows?thetvdb=22", "/lookup/shows?imdb=tt1", "/search/shows?q=Dark%20%26%20Co"]);
        let known = Entry { show: Some(AirShow { id: 9, ..Default::default() }), ..Default::default() };
        assert_eq!(urls(Some(&known)), ["/shows/9"]);
        assert_eq!(Want { year: 0, ..want("Dark", None) }.key(), None, "a name without a year is not certain");
    }

    #[test]
    fn a_name_needs_its_year_and_must_be_the_only_one() {
        let ask = Ask::Named(String::new());
        let list = |shows: &[String]| format!("[{}]", shows.iter().map(|s| format!(r#"{{"score":1,"show":{s}}}"#)).collect::<Vec<_>>().join(","));
        let find = |w: &Want, shows: &[String]| w.read(&ask, list(shows).as_bytes()).map(|(s, _)| s.id);
        let office = [wire_show(7, "The Office", "11", false), wire_show(8, "The Office", "22", false)];
        assert_eq!(find(&want("The Office", None), &office), None, "two shows share the name and the year");
        assert_eq!(find(&want("The Office", Some("33")), &office), None, "another id is another show");
        let dark = [wire_show(9, "Dark", "null", true), wire_show(10, "Dark Matter", "4", true)];
        assert_eq!(find(&Want { year: 2025, ..want("DARK (2024)", Some("33")) }, &dark), Some(9), "it has no id there");
        assert_eq!(find(&Want { year: 2017, ..want("Dark", None) }, &dark), None, "another year is another show");
        let traitors = [wire_show(1, "The Traitors", "1", true).replace("2024-05", "2023-01"), wire_show(2, "The Traitors", "2", true)];
        assert_eq!(find(&want("The Traitors", None), &traitors), Some(2), "the same year wins over a near one");
    }

    #[test]
    fn a_show_answer_says_whether_an_episode_is_announced() {
        let w = want("Das B\u{fc}ro", Some("22"));
        let ask = &w.asks(None)[0];
        let (show, next) = w.read(ask, wire_show(8, "The Office", "22", true).as_bytes()).expect("the id wins over any name");
        assert_eq!((show.id, show.year, show.channel.as_str(), next), (8, 2024, "HBO", true));
        assert!(!w.read(ask, wire_show(8, "The Office", "22", false).as_bytes()).unwrap().1);
        assert_eq!(w.read(ask, b"null"), None);
        assert_eq!(read_airings(b"<html>", NOW), None);
    }

    #[test]
    fn an_answer_stands_for_a_week_and_an_ended_shows_for_longer() {
        let w = want("Dune", Some("11"));
        let mut b = book(&[(48, w.clone(), &[])]);
        assert!(!b.owes(&w, NOW + 6 * DAY_S, false) && b.owes(&w, NOW + 7 * DAY_S, false));
        assert!(b.owes(&w, NOW + DAY_S, true), "its own page asks again after a day");
        b.put(&w, Entry { asked_at: NOW, show: Some(AirShow { ended: true, ..Default::default() }), airings: Vec::new() });
        assert!(!b.owes(&w, NOW + 30 * DAY_S, true));
        assert!(b.owes(&want("Other", Some("12")), NOW, false));
        assert!(!b.owes(&Want::default(), NOW, false), "nothing certain to ask");
    }

    #[test]
    fn todays_episode_stays_after_it_has_aired() {
        let w = want("Dune", Some("11"));
        let mut b = book(&[(7, w.clone(), &[("2026-12-23", "", "", 1, 1), ("2026-12-30", "", "", 1, 2)])]);
        b.put(&w, Entry { asked_at: NOW + 60, show: Some(AirShow { id: 7, ..Default::default() }), airings: Vec::new() });
        assert_eq!(b.get(&w).unwrap().airings.iter().map(|a| a.number).collect::<Vec<_>>(), [1]);
    }

    #[test]
    fn a_season_released_together_is_one_line() {
        let dune = show("1", "Dune", Some("11"));
        let b = book(&[(7, dune.want.clone(), &[
            ("2026-12-26", "", "", 3, 1), ("2026-12-26", "", "", 3, 2), ("2026-12-26", "", "", 3, 3), ("2026-12-27", "", "", 3, 4),
        ])]);
        let rows = build(&b, &[dune], &[], &Held::new(), RIYADH);
        let spans: Vec<_> = rows.iter().map(|r| (r.number, r.last, r.episode.as_str())).collect();
        assert_eq!(spans, [(1, 3, ""), (4, 4, "Ep 4")]);
    }

    #[test]
    fn a_show_on_two_servers_and_on_the_watchlist_is_listed_once() {
        let one: &[Ep<'_>] = &[("2026-12-26", "", "", 1, 1)];
        let library = [
            LibraryShow { guid: "plex://show/a".into(), ..show("a", "A", Some("1")) },
            LibraryShow { rk: "a2".into(), ..show("a2", "A", None) },
        ];
        let wished = [
            Wished { guid: "plex://show/a".into(), title: "Other".into(), year: 2024, ..Default::default() },
            Wished { guid: "plex://show/d".into(), title: "D".into(), year: 2024, hex: [9; 12], ..Default::default() },
        ];
        let b = book(&[(1, library[0].want.clone(), one), (1, library[1].want.clone(), one), (4, wished[1].want(), one)]);
        assert_eq!(wants(&library, &wished).len(), 3, "the Watchlist title in the library is not asked again");
        let rows = build(&b, &library, &wished, &Held::new(), RIYADH);
        assert_eq!(rows.iter().map(|r| r.show.as_str()).collect::<Vec<_>>(), ["A", "D"]);
        assert_eq!(rows[0].target, Target::Library { sid: ServerId::UNSET, rk: "a".into() });
        assert_eq!(rows[1].target, Target::Catalog { hex: [9; 12] });
    }

    #[test]
    fn only_an_episode_that_has_aired_can_be_on_a_server() {
        let dune = show("1", "Dune", Some("11"));
        let b = book(&[(7, dune.want.clone(), &[("2026-12-23", "", "", 1, 1), ("2026-12-30", "", "", 1, 2)])]);
        // The server holds a stand-in for the second one already.
        let held = Held::from([(ServerId::UNSET, "1".to_owned(), 1, 1), (ServerId::UNSET, "1".to_owned(), 1, 2)]);
        let rows = build(&b, &[dune], &[], &held, RIYADH);
        assert_eq!(rows.iter().map(|r| (r.aired, r.on_plex)).collect::<Vec<_>>(), [(true, true), (false, false)]);
    }

    #[test]
    fn the_saved_copy_reads_back_and_another_versions_is_refused() {
        let b = book(&[(7, want("Dune", Some("11")), &[("2026-12-26", "", "", 1, 1)])]);
        assert_eq!(Book::from_json(&b.to_json()), Some(b));
        assert_eq!(Book::from_json(b"{}"), None);
        assert_eq!(Book::from_json(br#"{"version":1,"fetched_at":1,"shows":[],"airings":[]}"#), None);
    }
}
