//! What the detail page's episode list shows, following CloudStream's `ResultViewModel2` and `EpisodeAdapter`.

use ruststream_core::models::{Episode, LoadResponse};
use ruststream_storage::ResumePosition;

const RANGE_SIZE: u32 = 20;
/// A season this long is still shown whole, so the last range is never a handful of episodes.
const RANGE_OVERLOAD: usize = 30;

const NUMBER_ASC: &str = "Episode (Ascending)";
const NUMBER_DESC: &str = "Episode (Descending)";
const RATING_HIGH: &str = "Rating (Highest)";
const RATING_LOW: &str = "Rating (Lowest)";
const DATE_NEW: &str = "Air Date (Newest)";
const DATE_OLD: &str = "Air Date (Oldest)";

/// Pick lists are empty when there is nothing to choose. Labels double as the selected values.
#[derive(Debug, Default, PartialEq)]
pub struct EpisodeView {
    pub seasons: Vec<String>,
    pub season: String,
    pub ranges: Vec<String>,
    pub range: String,
    pub sorts: Vec<String>,
    pub sort: String,
    pub count: String,
    /// Indexes into `LoadResponse::episodes`, in display order.
    pub rows: Vec<usize>,
}

pub fn number(ep: &Episode, index: usize) -> u32 {
    ep.episode.unwrap_or(index as u32 + 1)
}

fn season_label(season: u32) -> String {
    if season == 0 { "No Season".into() } else { format!("Season {season}") }
}

/// Unknown selections fall back to the season and range last watched, then to the first ones.
pub fn view(
    detail: &LoadResponse,
    history: &[ResumePosition],
    season: &str,
    range: &str,
    sort: &str,
    shown: impl Fn(&Episode) -> bool,
) -> EpisodeView {
    let eps = &detail.episodes;
    let num = |i: usize| number(&eps[i], i);
    let season_of = |i: usize| eps[i].season.unwrap_or(0);
    let watched = history
        .iter()
        .find(|h| h.media_url == detail.url)
        .and_then(|h| eps.iter().position(|e| e.data == h.episode_data));

    let mut seasons: Vec<u32> = (0..eps.len()).filter(|&i| shown(&eps[i])).map(season_of).collect();
    seasons.sort_unstable();
    seasons.dedup();
    let Some(&first) = seasons.first() else {
        return EpisodeView::default();
    };
    let current = seasons
        .iter()
        .copied()
        .find(|&s| season_label(s) == season)
        .or(watched.map(season_of).filter(|s| seasons.contains(s)))
        .unwrap_or(first);

    let mut rows: Vec<usize> = (0..eps.len()).filter(|&i| season_of(i) == current && shown(&eps[i])).collect();
    rows.sort_by_key(|&i| num(i));
    let count = format!("{} {}", rows.len(), if rows.len() == 1 { "Episode" } else { "Episodes" });

    let mut ranges = Vec::new();
    let mut range_label = String::new();
    if rows.len() > RANGE_OVERLOAD {
        let chunks: Vec<(String, Vec<usize>)> = rows
            .chunk_by(|&a, &b| {
                num(a).saturating_sub(1) / RANGE_SIZE == num(b).saturating_sub(1) / RANGE_SIZE
            })
            .map(|c| (format!("{}-{}", num(c[0]), num(c[c.len() - 1])), c.to_vec()))
            .collect();
        let pick = chunks
            .iter()
            .position(|(label, _)| label == range)
            .or_else(|| chunks.iter().position(|(_, c)| watched.is_some_and(|w| c.contains(&w))))
            .unwrap_or(0);
        if chunks.len() > 1 {
            ranges = chunks.iter().map(|(label, _)| label.clone()).collect();
            range_label = ranges[pick].clone();
        }
        rows = chunks[pick].1.clone();
    }

    let mut sorts: Vec<String> = Vec::new();
    if rows.len() > 1 {
        sorts.extend([NUMBER_ASC.into(), NUMBER_DESC.into()]);
        if rows.iter().any(|&i| eps[i].rating.is_some()) {
            sorts.extend([RATING_HIGH.into(), RATING_LOW.into()]);
        }
        if rows.iter().any(|&i| eps[i].air_date.is_some()) {
            sorts.extend([DATE_NEW.into(), DATE_OLD.into()]);
        }
    }
    let sort = sorts.iter().find(|s| *s == sort).or(sorts.first()).cloned().unwrap_or_default();
    let rating = |i: usize| eps[i].rating.unwrap_or(0.0);
    match sort.as_str() {
        NUMBER_DESC => rows.sort_by_key(|&i| std::cmp::Reverse(num(i))),
        RATING_HIGH => rows.sort_by(|&a, &b| rating(b).total_cmp(&rating(a))),
        RATING_LOW => rows.sort_by(|&a, &b| rating(a).total_cmp(&rating(b))),
        DATE_NEW => rows.sort_by_key(|&i| std::cmp::Reverse(eps[i].air_date)),
        DATE_OLD => rows.sort_by_key(|&i| eps[i].air_date),
        _ => {}
    }

    EpisodeView {
        season: season_label(current),
        seasons: if seasons.len() > 1 {
            seasons.into_iter().map(season_label).collect()
        } else {
            Vec::new()
        },
        ranges,
        range: range_label,
        sorts,
        sort,
        count,
        rows,
    }
}

/// The sort button's short text.
pub fn sort_button(sort: &str) -> &'static str {
    match sort {
        NUMBER_ASC => "Ep ↑",
        NUMBER_DESC => "Ep ↓",
        RATING_HIGH => "Rating ↓",
        RATING_LOW => "Rating ↑",
        DATE_NEW => "Date ↓",
        DATE_OLD => "Date ↑",
        _ => "",
    }
}

/// "3. Pilot", or "Episode 3" when the name is missing or only repeats the number.
pub fn title(ep: &Episode, index: usize) -> String {
    let n = number(ep, index);
    let name = ep.name.as_deref().map(str::trim).filter(|name| {
        let rest = name.strip_prefix("Episode ").or(name.strip_prefix("episode ")).unwrap_or(name);
        !rest.chars().all(|c| c.is_ascii_digit())
    });
    name.map_or_else(|| format!("Episode {n}"), |name| format!("{n}. {name}"))
}

/// 0.0 = not started, 1.0 = watched; the ends snap as in CloudStream's `getDisplayPosition`.
pub fn progress(ep: &Episode, media_url: &str, history: &[ResumePosition]) -> f32 {
    let Some(h) = history
        .iter()
        .find(|h| h.media_url == media_url && h.episode_data == ep.data && h.duration_ms > 0)
    else {
        return 0.0;
    };
    match h.position_ms as f32 / h.duration_ms as f32 {
        p if p < 0.02 => 0.0,
        p if p >= 0.95 => 1.0,
        p => p.max(0.05),
    }
}

/// "5d 3h 30m"
pub fn readable_minutes(minutes: i64) -> String {
    let parts = [(minutes / 1440, "d"), (minutes / 60 % 24, "h"), (minutes % 60, "m")];
    let shown: Vec<String> =
        parts.iter().filter(|(n, _)| *n > 0).map(|(n, unit)| format!("{n}{unit}")).collect();
    shown.join(" ")
}

/// The air date, or the time left until it. Both are Unix milliseconds.
pub fn air_date(date_ms: i64, now_ms: i64) -> String {
    if date_ms > now_ms {
        return format!("Upcoming in {}", readable_minutes(((date_ms - now_ms) / 60_000).max(1)));
    }
    // Days to a civil date: https://howardhinnant.github.io/date_algorithms.html#civil_from_days
    let z = date_ms.div_euclid(86_400_000) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    const MONTHS: [&str; 12] = [
        "January", "February", "March", "April", "May", "June", "July", "August", "September",
        "October", "November", "December",
    ];
    format!("{day} {} {year}", MONTHS[month as usize - 1])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ep(season: u32, episode: u32) -> Episode {
        Episode {
            data: format!("s{season}e{episode}"),
            season: Some(season),
            episode: Some(episode),
            ..Default::default()
        }
    }

    fn show(episodes: Vec<Episode>) -> LoadResponse {
        LoadResponse { url: "show".into(), episodes, ..Default::default() }
    }

    fn resume(data: &str, position_ms: u64) -> ResumePosition {
        ResumePosition {
            media_url: "show".into(),
            episode_data: data.into(),
            position_ms,
            duration_ms: 1000,
            updated_at: 0,
        }
    }

    #[test]
    fn long_season_splits_into_ranges_and_opens_at_the_last_watched() {
        let mut eps: Vec<Episode> = (1..=45).rev().map(|n| ep(2, n)).collect();
        eps.push(ep(1, 1));
        let d = show(eps);
        let v = view(&d, &[], "", "", "", |_| true);
        assert_eq!((v.season.as_str(), v.count.as_str()), ("Season 1", "1 Episode"));
        assert_eq!(v.seasons, ["Season 1", "Season 2"]);
        assert!(v.ranges.is_empty() && v.sorts.is_empty());

        let v = view(&d, &[resume("s2e23", 500)], "", "", "", |_| true);
        assert_eq!((v.season.as_str(), v.range.as_str()), ("Season 2", "21-40"));
        assert_eq!(v.ranges, ["1-20", "21-40", "41-45"]);
        assert_eq!(d.episodes[v.rows[0]].episode, Some(21));

        let v = view(&d, &[], "Season 2", "41-45", NUMBER_DESC, |_| true);
        assert_eq!((v.rows.len(), d.episodes[v.rows[0]].episode), (5, Some(45)));
        assert_eq!(view(&show(vec![]), &[], "", "", "", |_| true), EpisodeView::default());
        assert!(view(&show((1..=30).map(|n| ep(1, n)).collect()), &[], "", "", "", |_| true).ranges.is_empty());
    }

    #[test]
    fn rating_and_date_sorts_need_the_data() {
        let mut d = show(vec![ep(1, 1), ep(1, 2)]);
        assert_eq!(view(&d, &[], "", "", RATING_HIGH, |_| true).sort, NUMBER_ASC);
        d.episodes[1].rating = Some(9.0);
        let v = view(&d, &[], "", "", RATING_HIGH, |_| true);
        assert_eq!((v.sorts.len(), v.rows), (4, vec![1, 0]));
    }

    #[test]
    fn labels_match_cloudstream() {
        let named = |n: &str| title(&Episode { name: Some(n.into()), ..ep(1, 3) }, 0);
        assert_eq!(named("Pilot"), "3. Pilot");
        assert_eq!(named("Episode 3"), "Episode 3");
        assert_eq!(named("Episode 3: Gone"), "3. Episode 3: Gone");
        assert_eq!(named(" "), "Episode 3");
        assert_eq!(air_date(1_713_139_200_000, i64::MAX), "15 April 2024");
        assert_eq!(air_date(-86_400_000, 0), "31 December 1969");
        assert_eq!(air_date(1_709_164_800_000, i64::MAX), "29 February 2024");
        assert_eq!(air_date(90_061_000, 0), "Upcoming in 1d 1h 1m");
    }

    #[test]
    fn progress_snaps_at_both_ends() {
        let at = |ms| progress(&ep(1, 1), "show", &[resume("s1e1", ms)]);
        assert_eq!((at(10), at(30), at(500), at(960)), (0.0, 0.05, 0.5, 1.0));
        assert_eq!(progress(&ep(1, 2), "show", &[resume("s1e1", 500)]), 0.0);
    }
}
