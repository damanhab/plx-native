//! The calendar of upcoming episodes: the public schedule reduced to what the page needs, the
//! viewer's shows, and the pure match between the two.
//!
//! No IO and no clock here. `app::adapters::calendar` downloads the schedule, scans the libraries
//! and hands this module the bytes, the shows, the day and the zone; the page reads the published
//! [`CalendarView`]. The schedule is TVmaze's (CC BY-SA: the page credits it).
//!
//! A show is matched by its TheTVDB id, then its IMDb id, and only then by its name AND year. A
//! match that is not certain is no match: a wrong date is worse than a missing one.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use plx_plex::plex::ServerId;
use serde::{Deserialize, Serialize};

/// The days the page lists, today included.
pub const HORIZON_DAYS: i64 = 30;
/// The largest schedule accepted from the network (it was 8.7 MB on 2026-12-22).
pub const FEED_BYTE_LIMIT: usize = 24 * 1024 * 1024;
/// The largest compact copy accepted from disk.
pub const STORED_BYTE_LIMIT: usize = 8 * 1024 * 1024;
const STORED_VERSION: u32 = 1;
const DAY_S: i64 = 86_400;

/// One show the schedule names.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct AirShow {
    pub id: u32,
    pub name: String,
    /// The year it premiered; 0 when the schedule does not say.
    pub year: i32,
    pub tvdb: String,
    pub imdb: String,
    /// The network or streaming service, empty when none is named.
    pub channel: String,
}

/// One episode still to air.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Airing {
    /// Index into [`Schedule::shows`].
    pub show: u32,
    pub season: i32,
    /// 0 for a special the schedule does not number.
    pub number: i32,
    pub title: String,
    /// The instant it airs in Unix seconds; 0 when only the day is known (most streaming releases).
    pub at: i64,
    /// The day it airs where its channel is, in days since 1970-01-01.
    pub day: i64,
}

/// The downloaded schedule, reduced to the coming weeks. Every show is kept, not only the viewer's,
/// so a show added to a library later the same day has its dates at once.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Schedule {
    version: u32,
    pub fetched_at: i64,
    pub shows: Vec<AirShow>,
    pub airings: Vec<Airing>,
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
    #[serde(rename = "_embedded", default)]
    embedded: Option<WireEmbedded>,
}

#[derive(Deserialize)]
struct WireEmbedded {
    show: Option<WireShow>,
}

#[derive(Deserialize)]
struct WireShow {
    id: u32,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    premiered: Option<String>,
    #[serde(default)]
    network: Option<WireChannel>,
    #[serde(rename = "webChannel", default)]
    web_channel: Option<WireChannel>,
    #[serde(default)]
    externals: Option<WireExternals>,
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

impl Schedule {
    /// Reduce the downloaded schedule to the days the page can show. `None`: not a schedule.
    ///
    /// Read one episode at a time ([`Reduce`]): the whole reply as values would be several times
    /// its size, on a television with little memory to spare.
    pub fn parse(bytes: &[u8], now: i64) -> Option<Self> {
        use serde::Deserializer;
        let mut json = serde_json::Deserializer::from_slice(bytes);
        let mut out = json.deserialize_seq(Reduce { today: now.div_euclid(DAY_S) }).ok()?;
        out.version = STORED_VERSION;
        out.fetched_at = now;
        Some(out)
    }

    pub fn to_json(&self) -> Vec<u8> {
        serde_json::to_vec(self).unwrap_or_default()
    }

    /// The compact copy from disk; `None` for a damaged one, or another version's.
    pub fn from_json(bytes: &[u8]) -> Option<Self> {
        let out: Self = serde_json::from_slice(bytes).ok()?;
        let whole = out.airings.iter().all(|a| (a.show as usize) < out.shows.len());
        (out.version == STORED_VERSION && whole).then_some(out)
    }
}

struct Reduce {
    today: i64,
}

impl<'de> serde::de::Visitor<'de> for Reduce {
    type Value = Schedule;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a list of episodes")
    }

    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Schedule, A::Error> {
        let mut out = Schedule::default();
        let mut index: HashMap<u32, u32> = HashMap::new();
        while let Some(episode) = seq.next_element::<WireEpisode>()? {
            let Some(day) = episode.airdate.as_deref().and_then(day_of) else { continue };
            // A day either side: the viewer's day can be the channel's yesterday or tomorrow, and
            // the copy is read until the next day's download replaces it.
            if day < self.today - 1 || day > self.today + HORIZON_DAYS + 2 {
                continue;
            }
            let Some(show) = episode.embedded.and_then(|e| e.show) else { continue };
            let Some(name) = show.name.filter(|n| !n.is_empty()) else { continue };
            let at = *index.entry(show.id).or_insert_with(|| {
                let externals = show.externals;
                out.shows.push(AirShow {
                    id: show.id,
                    name,
                    year: show.premiered.as_deref().and_then(|p| p.get(..4)?.parse().ok()).unwrap_or(0),
                    tvdb: externals.as_ref().and_then(|e| e.thetvdb).map(|id| id.to_string()).unwrap_or_default(),
                    imdb: externals.and_then(|e| e.imdb).unwrap_or_default(),
                    channel: show.network.or(show.web_channel).and_then(|c| c.name).unwrap_or_default(),
                });
                (out.shows.len() - 1) as u32
            });
            let timed = episode.airtime.is_some_and(|t| !t.is_empty());
            out.airings.push(Airing {
                show: at,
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

/// A show one of the viewer's libraries holds.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LibraryShow {
    pub sid: ServerId,
    pub rk: String,
    /// `plex://show/…`, what a Watchlist row is matched to it by.
    pub guid: String,
    pub title: String,
    pub year: i32,
    pub tvdb: Option<String>,
    pub imdb: Option<String>,
    pub thumb: String,
    /// The viewer has watched some of it.
    pub watching: bool,
}

/// Every show the viewer's servers hold, and the newest episodes already on them.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Library {
    pub shows: Vec<LibraryShow>,
    /// `(server, show, season, episode)`.
    pub held: HashSet<(ServerId, String, i32, i32)>,
}

/// A show on the viewer's Watchlist.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Wished {
    pub guid: String,
    pub hex: [u8; 12],
    pub title: String,
    pub year: i32,
    pub thumb: String,
}

/// What OK on a row opens.
#[derive(Clone, Debug, PartialEq)]
pub enum Target {
    Library { sid: ServerId, rk: String },
    /// On no server the viewer has: the catalog page of a Watchlist title.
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
    /// Every library copy of the show, for a show page asking for its next episode.
    pub copies: Vec<(ServerId, String)>,
    /// A show the viewer watches or has on the Watchlist.
    pub mine: bool,
    /// Already on one of the viewer's servers.
    pub on_plex: bool,
}

/// Which shows the page lists.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Scope {
    #[default]
    Mine,
    All,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Status {
    #[default]
    Loading,
    Ready,
    /// The schedule or the libraries could not be read, and there is nothing older to show.
    Failed,
}

/// What the screens read.
#[derive(Clone, Debug, Default)]
pub struct CalendarView {
    /// Moves whenever anything below does; the view's whole identity.
    pub revision: u64,
    pub status: Status,
    pub scope: Scope,
    /// The viewer's day, in days since 1970-01-01.
    pub today: i64,
    pub utc_offset_s: i32,
    /// The server that fetches a Watchlist-only title's poster.
    pub art_server: ServerId,
    pub rows: Arc<Vec<Row>>,
}

impl PartialEq for CalendarView {
    fn eq(&self, other: &Self) -> bool {
        self.revision == other.revision
    }
}

impl CalendarView {
    /// The next episode of a library show that is not on a server yet.
    pub fn next_episode(&self, sid: ServerId, rk: &str) -> Option<&Row> {
        self.rows.iter().find(|r| !r.on_plex && r.copies.iter().any(|(s, k)| *s == sid && k == rk))
    }
}

/// A name as it is compared: letters and digits only, without a trailing `(2019)`.
fn plain_name(name: &str) -> String {
    let name = name.trim();
    let name = match name.rfind('(') {
        Some(at) if name.ends_with(')') && name[at + 1..name.len() - 1].bytes().all(|b| b.is_ascii_digit()) => &name[..at],
        _ => name,
    };
    name.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect()
}

struct Matcher<'a> {
    shows: &'a [AirShow],
    tvdb: HashMap<&'a str, usize>,
    imdb: HashMap<&'a str, usize>,
    names: HashMap<String, Vec<usize>>,
}

impl<'a> Matcher<'a> {
    fn new(shows: &'a [AirShow]) -> Self {
        let mut out = Self { shows, tvdb: HashMap::new(), imdb: HashMap::new(), names: HashMap::new() };
        for (i, show) in shows.iter().enumerate() {
            if !show.tvdb.is_empty() {
                out.tvdb.insert(&show.tvdb, i);
            }
            if !show.imdb.is_empty() {
                out.imdb.insert(&show.imdb, i);
            }
            out.names.entry(plain_name(&show.name)).or_default().push(i);
        }
        out
    }

    fn find(&self, tvdb: Option<&str>, imdb: Option<&str>, title: &str, year: i32) -> Option<usize> {
        if let Some(i) = tvdb.and_then(|id| self.tvdb.get(id)).or_else(|| self.imdb.get(imdb?)) {
            return Some(*i);
        }
        let name = plain_name(title);
        if name.is_empty() || year == 0 {
            return None;
        }
        let differs = |mine: Option<&str>, theirs: &str| mine.is_some_and(|m| !theirs.is_empty() && m != theirs);
        let mut near = self.names.get(&name)?.iter().copied().filter(|&i| {
            let show = &self.shows[i];
            show.year != 0 && (show.year - year).abs() <= 1 && !differs(tvdb, &show.tvdb) && !differs(imdb, &show.imdb)
        });
        let only = near.next()?;
        near.next().is_none().then_some(only)
    }
}

/// The viewer's side of one scheduled show.
struct Followed<'a> {
    best: Option<&'a LibraryShow>,
    copies: Vec<(ServerId, String)>,
    wished: Option<&'a Wished>,
}

/// Every upcoming episode of every show the viewer has, in the order the page lists them.
pub fn build(schedule: &Schedule, library: &Library, wished: &[Wished], now: i64, utc_offset_s: i32) -> Vec<Row> {
    let matcher = Matcher::new(&schedule.shows);
    let mut followed: HashMap<usize, Followed<'_>> = HashMap::new();
    let mut by_guid: HashMap<&str, usize> = HashMap::new();
    for show in &library.shows {
        let Some(i) = matcher.find(show.tvdb.as_deref(), show.imdb.as_deref(), &show.title, show.year) else { continue };
        if !show.guid.is_empty() {
            by_guid.insert(&show.guid, i);
        }
        let entry = followed.entry(i).or_insert(Followed { best: None, copies: Vec::new(), wished: None });
        entry.copies.push((show.sid, show.rk.clone()));
        if entry.best.is_none_or(|best| show.watching && !best.watching) {
            entry.best = Some(show);
        }
    }
    for wish in wished {
        let found = by_guid.get(wish.guid.as_str()).copied().or_else(|| matcher.find(None, None, &wish.title, wish.year));
        if let Some(i) = found {
            followed.entry(i).or_insert(Followed { best: None, copies: Vec::new(), wished: None }).wished = Some(wish);
        }
    }

    let offset = i64::from(utc_offset_s);
    let today = (now + offset).div_euclid(DAY_S);
    let mut seen: HashSet<(u32, i32, i32)> = HashSet::new();
    let mut rows: Vec<(u32, Row)> = Vec::new();
    for airing in &schedule.airings {
        let Some(who) = followed.get(&(airing.show as usize)) else { continue };
        let day = if airing.at > 0 { (airing.at + offset).div_euclid(DAY_S) } else { airing.day };
        if day < today || day >= today + HORIZON_DAYS {
            continue;
        }
        if airing.number > 0 && !seen.insert((airing.show, airing.season, airing.number)) {
            continue;
        }
        let show = &schedule.shows[airing.show as usize];
        let (title, thumb, target) = match (who.best, who.wished) {
            (Some(best), _) => (&best.title, &best.thumb, Target::Library { sid: best.sid, rk: best.rk.clone() }),
            (None, Some(wish)) => (&wish.title, &wish.thumb, Target::Catalog { hex: wish.hex }),
            (None, None) => continue,
        };
        rows.push((airing.show, Row {
            day,
            at: airing.at,
            show: title.clone(),
            season: airing.season,
            number: airing.number,
            last: airing.number,
            episode: airing.title.clone(),
            channel: show.channel.clone(),
            thumb: thumb.clone(),
            target,
            mine: who.wished.is_some() || who.best.is_some_and(|b| b.watching),
            on_plex: who.copies.iter()
                .any(|(sid, rk)| library.held.contains(&(*sid, rk.clone(), airing.season, airing.number))),
            copies: who.copies.clone(),
        }));
    }
    // An unknown time sorts after the known ones of its day.
    rows.sort_by(|(a_id, a), (b_id, b)| {
        let key = |r: &Row| (r.day, if r.at > 0 { r.at } else { i64::MAX });
        key(a).cmp(&key(b)).then_with(|| a.show.cmp(&b.show)).then(a_id.cmp(b_id))
            .then((a.season, a.number).cmp(&(b.season, b.number)))
    });
    // A season released at once is one line, not ten.
    let mut out: Vec<(u32, Row)> = Vec::with_capacity(rows.len());
    for (id, row) in rows {
        if let Some((last_id, last)) = out.last_mut() {
            if *last_id == id && last.day == row.day && last.season == row.season
                && last.on_plex == row.on_plex && last.number > 0 && row.number == last.last + 1
            {
                last.last = row.number;
                last.episode.clear();
                continue;
            }
        }
        out.push((id, row));
    }
    out.into_iter().map(|(_, row)| row).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 2026-12-23 09:00 UTC, noon in Riyadh.
    const NOW: i64 = 1_798_016_400;
    const RIYADH: i32 = 3 * 3_600;

    fn wire(id: u32, name: &str, tvdb: &str, episodes: &[(&str, &str, &str, i32, i32)]) -> Vec<String> {
        episodes.iter().map(|(date, time, stamp, season, number)| format!(
            r#"{{"id":1,"name":"Ep {number}","season":{season},"number":{number},"airdate":"{date}","airtime":"{time}","airstamp":"{stamp}","rating":{{"average":null}},"_embedded":{{"show":{{"id":{id},"name":"{name}","premiered":"2024-05-01","network":null,"webChannel":{{"name":"HBO"}},"externals":{{"tvrage":null,"thetvdb":{tvdb},"imdb":null}},"image":null}}}}}}"#
        )).collect()
    }

    fn schedule(parts: Vec<Vec<String>>) -> Schedule {
        let json = format!("[{}]", parts.concat().join(","));
        Schedule::parse(json.as_bytes(), NOW).expect("a schedule")
    }

    fn sid() -> ServerId { ServerId::UNSET }

    fn show(rk: &str, title: &str, tvdb: Option<&str>) -> LibraryShow {
        LibraryShow { sid: sid(), rk: rk.into(), title: title.into(), year: 2024, tvdb: tvdb.map(Into::into), ..Default::default() }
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
        let s = schedule(vec![wire(7, "Dune", "11", &[("2026-12-26", "21:00", "2026-12-27T02:00:00+00:00", 2, 5)])]);
        let library = Library { shows: vec![show("1", "Dune", Some("11"))], ..Default::default() };
        let rows = build(&s, &library, &[], NOW, RIYADH);
        assert_eq!(rows.len(), 1);
        assert_eq!(crate::watchlist::ymd_of_unix_days(rows[0].day), "2026-12-27");
        assert_eq!((rows[0].season, rows[0].number, rows[0].channel.as_str()), (2, 5, "HBO"));
    }

    #[test]
    fn a_release_without_a_time_keeps_its_day_and_no_clock() {
        let s = schedule(vec![wire(7, "Dune", "11", &[("2026-12-26", "", "2026-12-26T12:00:00+00:00", 1, 1)])]);
        let library = Library { shows: vec![show("1", "Dune", Some("11"))], ..Default::default() };
        let rows = build(&s, &library, &[], NOW, 14 * 3_600);
        assert_eq!((rows[0].at, crate::watchlist::ymd_of_unix_days(rows[0].day).as_str()), (0, "2026-12-26"));
    }

    #[test]
    fn only_the_next_thirty_days_are_listed() {
        let days = [("2026-12-22", "", "", 1, 1), ("2026-12-23", "", "", 1, 2), ("2027-01-21", "", "", 1, 4), ("2027-01-22", "", "", 1, 6)];
        let s = schedule(vec![wire(7, "Dune", "11", &days)]);
        let library = Library { shows: vec![show("1", "Dune", Some("11"))], ..Default::default() };
        let numbers: Vec<i32> = build(&s, &library, &[], NOW, RIYADH).iter().map(|r| r.number).collect();
        assert_eq!(numbers, [2, 4]);
    }

    #[test]
    fn an_id_decides_and_a_name_needs_its_year() {
        let one = [("2026-12-26", "", "", 1, 1)];
        let s = schedule(vec![wire(7, "The Office", "11", &one), wire(8, "The Office", "22", &one), wire(9, "Dark", "null", &one)]);
        let find = |tvdb, title, year| {
            Matcher::new(&s.shows).find(tvdb, None, title, year).map(|i| s.shows[i].id)
        };
        assert_eq!(find(Some("22"), "Das Büro", 0), Some(8), "the id wins over any name");
        assert_eq!(find(None, "The Office", 2024), None, "two shows share the name and the year");
        assert_eq!(find(Some("33"), "The Office", 2024), None, "another id is another show");
        assert_eq!(find(Some("33"), "DARK (2024)", 2025), Some(9), "the schedule has no id for it");
        assert_eq!(find(None, "Dark", 2017), None, "another year is another show");
        assert_eq!(find(None, "Dark", 0), None, "no year is not certain");
    }

    #[test]
    fn a_season_released_together_is_one_line() {
        let s = schedule(vec![wire(7, "Dune", "11", &[
            ("2026-12-26", "", "", 3, 1), ("2026-12-26", "", "", 3, 2), ("2026-12-26", "", "", 3, 3), ("2026-12-27", "", "", 3, 4),
        ])]);
        let library = Library { shows: vec![show("1", "Dune", Some("11"))], ..Default::default() };
        let rows = build(&s, &library, &[], NOW, RIYADH);
        let spans: Vec<_> = rows.iter().map(|r| (r.number, r.last, r.episode.as_str())).collect();
        assert_eq!(spans, [(1, 3, ""), (4, 4, "Ep 4")]);
    }

    #[test]
    fn mine_is_what_is_watched_or_on_the_watchlist() {
        let one = [("2026-12-26", "", "", 1, 1)];
        let s = schedule(vec![wire(1, "A", "1", &one), wire(2, "B", "2", &one), wire(3, "C", "3", &one), wire(4, "D", "4", &one)]);
        let library = Library {
            shows: vec![
                LibraryShow { watching: true, ..show("a", "A", Some("1")) },
                LibraryShow { guid: "plex://show/b".into(), ..show("b", "B", Some("2")) },
                show("c", "C", Some("3")),
            ],
            ..Default::default()
        };
        let wished = [
            Wished { guid: "plex://show/b".into(), title: "Other".into(), ..Default::default() },
            Wished { guid: "plex://show/d".into(), title: "D".into(), year: 2024, hex: [9; 12], ..Default::default() },
        ];
        let rows = build(&s, &library, &wished, NOW, RIYADH);
        let mine: Vec<_> = rows.iter().map(|r| (r.show.as_str(), r.mine)).collect();
        assert_eq!(mine, [("A", true), ("B", true), ("C", false), ("D", true)]);
        assert_eq!(rows[3].target, Target::Catalog { hex: [9; 12] });
        assert_eq!(rows[1].target, Target::Library { sid: sid(), rk: "b".into() });
    }

    #[test]
    fn an_episode_already_held_is_marked_and_is_not_the_next_one() {
        let s = schedule(vec![wire(7, "Dune", "11", &[("2026-12-23", "", "", 1, 1), ("2026-12-30", "", "", 1, 2)])]);
        let library = Library {
            shows: vec![show("1", "Dune", Some("11")), LibraryShow { watching: true, ..show("9", "Dune", Some("11")) }],
            held: HashSet::from([(sid(), "1".to_owned(), 1, 1)]),
        };
        let rows = build(&s, &library, &[], NOW, RIYADH);
        assert_eq!(rows.iter().map(|r| r.on_plex).collect::<Vec<_>>(), [true, false]);
        assert_eq!(rows[0].target, Target::Library { sid: sid(), rk: "9".into() }, "the copy being watched opens");
        let view = CalendarView { rows: Arc::new(rows), ..Default::default() };
        assert_eq!(view.next_episode(sid(), "1").map(|r| r.number), Some(2));
        assert_eq!(view.next_episode(sid(), "2"), None);
    }

    #[test]
    fn the_saved_copy_reads_back_and_a_damaged_one_is_refused() {
        let s = schedule(vec![wire(7, "Dune", "11", &[("2026-12-26", "", "", 1, 1)])]);
        assert_eq!(Schedule::from_json(&s.to_json()), Some(s.clone()));
        assert_eq!(Schedule::from_json(b"{}"), None);
        let torn = Schedule { shows: Vec::new(), ..s };
        assert_eq!(Schedule::from_json(&torn.to_json()), None, "an episode of a show that is not there");
        assert_eq!(Schedule::parse(b"<html>", NOW), None);
    }
}
