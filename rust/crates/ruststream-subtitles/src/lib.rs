use std::collections::HashMap;

use async_trait::async_trait;
use ruststream_core::error::RustStreamError;
use ruststream_core::models::SubtitleFile;
use ruststream_core::utils::to_ietf_lang_tag;
use ruststream_http::client::HttpClient;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use url::form_urlencoded;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubtitleCue {
    pub start_ms: u64,
    pub end_ms: u64,
    pub text: String,
}

/// Parse SRT subtitle text into timed `SubtitleCue`s.
pub fn parse_srt(input: &str) -> Result<Vec<SubtitleCue>, RustStreamError> {
    let normalized = input.replace("\r\n", "\n");
    let mut cues = Vec::new();
    for block in normalized.split("\n\n") {
        let mut lines = block.lines().map(str::trim).filter(|l| !l.is_empty());
        let Some(first) = lines.next() else { continue };
        let time_line = if first.contains("-->") {
            first
        } else {
            lines.next().unwrap_or(first)
        };
        let Some((start_s, end_s)) = time_line.split_once("-->") else {
            // No timestamp: this is the rest of a cue whose text contains a blank line.
            if let Some(prev) = cues.last_mut() {
                let prev: &mut SubtitleCue = prev;
                prev.text.push('\n');
                prev.text.push_str(&block.lines().map(str::trim).collect::<Vec<_>>().join("\n"));
            }
            continue;
        };
        // Some files put `X1:.. Y1:..` coordinates after the end time.
        let end_s = end_s.split_whitespace().next().unwrap_or("");
        let text = lines.collect::<Vec<_>>().join("\n");
        cues.push(SubtitleCue {
            start_ms: parse_timestamp_ms(start_s)?,
            end_ms: parse_timestamp_ms(end_s)?,
            text,
        });
    }
    Ok(cues)
}

/// Convert SRT content into WebVTT format for browser/player `<track>` elements.
pub fn srt_to_vtt(input: &str) -> Result<String, RustStreamError> {
    let cues = parse_srt(input)?;
    let mut out = String::from("WEBVTT\n\n");
    for cue in cues {
        out.push_str(&format!(
            "{} --> {}\n{}\n\n",
            format_vtt_ms(cue.start_ms),
            format_vtt_ms(cue.end_ms),
            cue.text
        ));
    }
    Ok(out)
}

fn parse_timestamp_ms(raw: &str) -> Result<u64, RustStreamError> {
    let clean = raw.trim().replace(',', ".");
    let mut parts = clean.split(':');
    let h: u64 = parts
        .next()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| RustStreamError::Parse(format!("invalid hours in `{raw}`")))?;
    let m: u64 = parts
        .next()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| RustStreamError::Parse(format!("invalid minutes in `{raw}`")))?;
    let sec_ms = parts
        .next()
        .ok_or_else(|| RustStreamError::Parse(format!("invalid seconds in `{raw}`")))?;
    let (s_str, ms_str) = sec_ms.split_once('.').unwrap_or((sec_ms, "0"));
    let s: u64 = s_str
        .parse()
        .map_err(|_| RustStreamError::Parse(format!("invalid seconds in `{raw}`")))?;
    let ms: u64 = ms_str
        .parse()
        .map_err(|_| RustStreamError::Parse(format!("invalid millis in `{raw}`")))?;
    Ok(((h * 3600 + m * 60 + s) * 1000) + ms)
}

fn format_vtt_ms(total_ms: u64) -> String {
    let ms = total_ms % 1000;
    let total_s = total_ms / 1000;
    let s = total_s % 60;
    let m = (total_s / 60) % 60;
    let h = total_s / 3600;
    format!("{h:02}:{m:02}:{s:02}.{ms:03}")
}

#[derive(Debug, Clone, Default)]
pub struct SubtitleSearchQuery {
    pub query: String,
    pub imdb_id: Option<String>,
    pub lang: Option<String>,
    pub season: Option<u32>,
    pub episode: Option<u32>,
}

#[async_trait]
pub trait SubtitleProvider: Send + Sync {
    fn name(&self) -> &str;
    async fn search(&self, query: &SubtitleSearchQuery) -> Result<Vec<SubtitleFile>, RustStreamError>;
}

#[derive(Deserialize)]
struct SubdlResponse {
    #[serde(default)]
    subtitles: Vec<SubdlEntry>,
}

#[derive(Deserialize)]
struct SubdlEntry {
    #[serde(default)]
    lang: String,
    #[serde(default)]
    url: String,
}

pub fn parse_subdl_response(raw: &str) -> Result<Vec<SubtitleFile>, RustStreamError> {
    let parsed: SubdlResponse =
        serde_json::from_str(raw).map_err(|e| RustStreamError::Parse(e.to_string()))?;
    Ok(parsed
        .subtitles
        .into_iter()
        .filter(|s| !s.url.is_empty())
        .map(|s| {
            let full_url = if s.url.starts_with("http") {
                s.url
            } else {
                format!("https://dl.subdl.com{}", s.url)
            };
            let lang = to_ietf_lang_tag(&s.lang).map_or(s.lang, str::to_string);
            SubtitleFile {
                lang,
                url: full_url,
                headers: Default::default(),
            }
        })
        .collect())
}

pub struct SubdlClient {
    http: HttpClient,
    api_key: String,
}

impl SubdlClient {
    pub fn new(http: HttpClient, api_key: impl Into<String>) -> Self {
        Self {
            http,
            api_key: api_key.into(),
        }
    }
}

#[async_trait]
impl SubtitleProvider for SubdlClient {
    fn name(&self) -> &str {
        "SubDL"
    }

    async fn search(&self, q: &SubtitleSearchQuery) -> Result<Vec<SubtitleFile>, RustStreamError> {
        let body = self.http.get_text(&subdl_search_url(&self.api_key, q), None).await?;
        parse_subdl_response(&body)
    }
}

fn subdl_search_url(api_key: &str, q: &SubtitleSearchQuery) -> String {
    let mut qs = form_urlencoded::Serializer::new(String::new());
    qs.append_pair("api_key", api_key).append_pair("film_name", &q.query);
    if let Some(imdb) = &q.imdb_id {
        qs.append_pair("imdb_id", imdb);
    }
    if let Some(lang) = &q.lang {
        qs.append_pair("languages", lang);
    }
    if let Some(season) = q.season {
        qs.append_pair("season_number", &season.to_string());
    }
    if let Some(episode) = q.episode {
        qs.append_pair("episode_number", &episode.to_string());
    }
    format!("https://api.subdl.com/api/v1/subtitles?{}", qs.finish())
}

/// Where subtitles can be searched. Most need an API key of the user's own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SubtitleService {
    OpenSubtitles,
    Subdl,
    SubSource,
    Addic7ed,
}

impl SubtitleService {
    pub const ALL: [Self; 4] = [Self::OpenSubtitles, Self::Subdl, Self::SubSource, Self::Addic7ed];

    pub fn needs_key(self) -> bool {
        self != Self::Addic7ed
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::OpenSubtitles => "OpenSubtitles",
            Self::Subdl => "SubDL",
            Self::SubSource => "SubSource",
            Self::Addic7ed => "Addic7ed",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubtitleHit {
    pub service: SubtitleService,
    pub release: String,
    pub lang: String,
    /// File id or URL, whichever the service downloads by.
    reference: String,
}

fn text(v: &Value, key: &str) -> Option<String> {
    match v.get(key)? {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn list<'a>(v: &'a Value, key: &str) -> impl Iterator<Item = &'a Value> {
    v.get(key).and_then(Value::as_array).into_iter().flatten()
}

fn parse(raw: &str) -> Result<Value, RustStreamError> {
    serde_json::from_str(raw).map_err(|e| RustStreamError::Parse(e.to_string()))
}

/// Search one service.
pub async fn search_subtitles(
    http: &HttpClient,
    service: SubtitleService,
    key: &str,
    q: &SubtitleSearchQuery,
) -> Result<Vec<SubtitleHit>, RustStreamError> {
    let lang = q.lang.as_deref().unwrap_or("en");
    match service {
        SubtitleService::Subdl => {
            let query = SubtitleSearchQuery { lang: Some(lang.to_ascii_uppercase()), ..q.clone() };
            Ok(parse_subdl_hits(&parse(&http.get_text(&subdl_search_url(key, &query), None).await?)?))
        }
        SubtitleService::OpenSubtitles => {
            // In its own block: the serializer must be gone before the await.
            let url = {
                let mut qs = form_urlencoded::Serializer::new(String::new());
                // The service redirects unless parameters are lower case and in alphabetical order.
                if let Some(e) = q.episode {
                    qs.append_pair("episode_number", &e.to_string());
                }
                match q.imdb_id.as_deref().map(|id| id.trim_start_matches("tt").trim_start_matches('0')) {
                    Some(id) if q.season.is_some() => qs.append_pair("languages", lang).append_pair("parent_imdb_id", id),
                    Some(id) => qs.append_pair("imdb_id", id).append_pair("languages", lang),
                    None => qs.append_pair("languages", lang).append_pair("query", &q.query.to_lowercase()),
                };
                if let Some(s) = q.season {
                    qs.append_pair("season_number", &s.to_string());
                }
                format!("https://api.opensubtitles.com/api/v1/subtitles?{}", qs.finish())
            };
            let headers = HashMap::from([("Api-Key".into(), key.to_string())]);
            Ok(parse_opensubtitles_hits(&parse(&http.get_text(&url, Some(&headers)).await?)?))
        }
        SubtitleService::Addic7ed => {
            let words = match (q.season, q.episode) {
                (Some(s), Some(e)) => format!("{} {s}x{e:02}", q.query),
                _ => q.query.clone(),
            };
            let words: String = form_urlencoded::byte_serialize(words.as_bytes()).collect();
            let found = http.get_text(&format!("{ADDIC7ED}search.php?search={words}&Submit=Search"), None).await?;
            let Some(path) = addic7ed_page(&found, q) else { return Ok(Vec::new()) };
            let page = url::Url::parse(ADDIC7ED)
                .and_then(|base| base.join(path))
                .map_err(|e| RustStreamError::Parse(e.to_string()))?;
            Ok(parse_addic7ed_hits(&http.get_text(page.as_str(), None).await?, lang))
        }
        SubtitleService::SubSource => {
            const API: &str = "https://api.subsource.net/api/v1";
            let headers = HashMap::from([("X-API-Key".into(), key.to_string())]);
            let encode = |s: &str| form_urlencoded::byte_serialize(s.as_bytes()).collect::<String>();
            let search = match &q.imdb_id {
                Some(id) => format!("searchType=imdb&imdb={}", encode(id)),
                None => format!("searchType=text&q={}", encode(&q.query)),
            };
            let found = parse(&http.get_text(&format!("{API}/movies/search?{search}"), Some(&headers)).await?)?;
            // Each season of a show is an entry of its own.
            let season = |m: &&Value| q.season.is_none() || m.get("season").and_then(Value::as_u64) == q.season.map(u64::from);
            let Some(id) = list(&found, "data").find(season).and_then(|m| text(m, "movieId")) else {
                return Ok(Vec::new());
            };
            let url = format!("{API}/subtitles?movieId={}&language={}&limit=100", encode(&id), encode(&language_name(lang)));
            let hits = parse_subsource_hits(&parse(&http.get_text(&url, Some(&headers)).await?)?, lang);
            Ok(match q.episode {
                Some(e) => hits.into_iter().filter(|h| names_episode(&h.release, e)).collect(),
                None => hits,
            })
        }
    }
}

const ADDIC7ED: &str = "https://www.addic7ed.com/";

/// The page of the searched episode or movie among the results. The show of that very name goes first:
/// a search for "Dark Matter" also finds "Dark Matter (2024)".
fn addic7ed_page<'a>(html: &'a str, q: &SubtitleSearchQuery) -> Option<&'a str> {
    let plain = |s: &str| s.chars().filter(|c| c.is_alphanumeric()).collect::<String>().to_lowercase();
    let links = || html.split("href=\"").skip(1).filter_map(|h| h.split('"').next());
    let (Some(season), Some(episode)) = (q.season, q.episode) else {
        return links().find(|l| l.starts_with("movie/"));
    };
    let of_episode = |l: &&str| {
        let mut parts = l.split('/').skip(2);
        l.starts_with("serie/")
            && parts.next().and_then(|n| n.parse().ok()) == Some(season)
            && parts.next().and_then(|n| n.parse().ok()) == Some(episode)
    };
    let same_name = |l: &&str| l.split('/').nth(1).is_some_and(|name| plain(name) == plain(&q.query));
    links().filter(of_episode).find(same_name).or_else(|| links().find(of_episode))
}

/// Finished subtitles in one language. A version's newest edit comes last in its list of links.
fn parse_addic7ed_hits(html: &str, lang: &str) -> Vec<SubtitleHit> {
    let wanted = language_name(lang);
    let mut hits = Vec::new();
    for version in html.split("class=\"NewsTitle\"").skip(1) {
        let Some(name) = version.split("Version ").nth(1).and_then(|v| v.split([',', '<']).next()) else { continue };
        for entry in version.split("class=\"language\">").skip(1) {
            let language = entry.split('<').next().unwrap_or_default().trim().to_lowercase();
            if !language.starts_with(&wanted) || !entry.contains("<b>Completed") {
                continue;
            }
            let link = entry
                .split("href=\"/")
                .skip(1)
                .filter_map(|h| h.split('"').next())
                .filter(|h| h.starts_with("original/") || h.starts_with("updated/"))
                .last();
            if let Some(link) = link {
                hits.push(SubtitleHit {
                    service: SubtitleService::Addic7ed,
                    release: name.trim().into(),
                    lang: lang.into(),
                    reference: format!("{ADDIC7ED}{link}"),
                });
            }
        }
    }
    hits
}

/// SubSource and Addic7ed want the English name of a language.
fn language_name(tag: &str) -> String {
    const NAMES: [(&str, &str); 20] = [
        ("en", "english"), ("ja", "japanese"), ("es", "spanish"), ("fr", "french"), ("de", "german"),
        ("it", "italian"), ("pt", "portuguese"), ("ru", "russian"), ("ko", "korean"), ("zh", "chinese"),
        ("ar", "arabic"), ("hi", "hindi"), ("tr", "turkish"), ("pl", "polish"), ("nl", "dutch"),
        ("sv", "swedish"), ("id", "indonesian"), ("vi", "vietnamese"), ("th", "thai"), ("uk", "ukrainian"),
    ];
    NAMES.iter().find(|(t, _)| *t == tag).map_or(tag, |(_, name)| name).to_string()
}

/// Whether a release name such as `Show.S01E03.720p` is for this episode, or names none (a season pack).
fn names_episode(release: &str, episode: u32) -> bool {
    let lower = release.to_ascii_lowercase();
    let named: Vec<u32> = lower
        .match_indices('e')
        .filter(|(i, _)| lower[..*i].ends_with(|c: char| c.is_ascii_digit()))
        .filter_map(|(i, _)| {
            let digits: String = lower[i + 1..].chars().take_while(char::is_ascii_digit).collect();
            digits.parse().ok()
        })
        .collect();
    named.is_empty() || named.contains(&episode)
}

fn parse_subdl_hits(v: &Value) -> Vec<SubtitleHit> {
    list(v, "subtitles")
        .filter_map(|s| {
            Some(SubtitleHit {
                service: SubtitleService::Subdl,
                release: text(s, "release_name").or(text(s, "name"))?,
                lang: text(s, "lang").or(text(s, "language")).unwrap_or_default(),
                reference: format!("https://dl.subdl.com{}", text(s, "url").filter(|u| u.starts_with('/'))?),
            })
        })
        .collect()
}

fn parse_opensubtitles_hits(v: &Value) -> Vec<SubtitleHit> {
    list(v, "data")
        .filter_map(|s| {
            let a = s.get("attributes")?;
            let file = list(a, "files").next()?;
            Some(SubtitleHit {
                service: SubtitleService::OpenSubtitles,
                release: text(a, "release").or(text(file, "file_name"))?,
                lang: text(a, "language").unwrap_or_default(),
                reference: text(file, "file_id")?,
            })
        })
        .collect()
}

fn parse_subsource_hits(v: &Value, lang: &str) -> Vec<SubtitleHit> {
    list(v, "data")
        .filter_map(|s| {
            let release = match s.get("releaseInfo") {
                Some(Value::Array(names)) => names.iter().filter_map(Value::as_str).next().map(str::to_string),
                _ => text(s, "releaseInfo"),
            };
            Some(SubtitleHit {
                service: SubtitleService::SubSource,
                release: release.unwrap_or_else(|| "Unnamed release".into()),
                lang: lang.into(),
                reference: text(s, "subtitleId")?,
            })
        })
        .collect()
}

/// Fetch a search result. Returns the file's extension and content.
pub async fn download_subtitle(
    http: &HttpClient,
    hit: &SubtitleHit,
    key: &str,
    episode: Option<u32>,
) -> Result<(String, Vec<u8>), RustStreamError> {
    let bytes = match hit.service {
        SubtitleService::Subdl => http.get_bytes(&hit.reference).await?,
        SubtitleService::Addic7ed => {
            // It refuses downloads that do not come from its own pages.
            let headers = HashMap::from([("Referer".into(), ADDIC7ED.to_string())]);
            let bytes = http.get_bytes_with(&hit.reference, &headers).await?;
            if bytes.trim_ascii_start().starts_with(b"<") {
                return Err(RustStreamError::ErrorLoading("Addic7ed sent no subtitle; its daily limit may be reached".into()));
            }
            bytes
        }
        SubtitleService::OpenSubtitles => {
            let headers = HashMap::from([("Api-Key".into(), key.to_string()), ("Accept".into(), "application/json".into())]);
            let file: u64 = hit.reference.parse().map_err(|_| RustStreamError::Parse("bad subtitle id".into()))?;
            let body = serde_json::json!({ "file_id": file, "sub_format": "srt" });
            let raw = http.post_json("https://api.opensubtitles.com/api/v1/download", &body, Some(&headers)).await?;
            let link = text(&parse(&raw)?, "link")
                .filter(|l| l.starts_with("https://"))
                .ok_or_else(|| RustStreamError::ErrorLoading("OpenSubtitles sent no download link".into()))?;
            http.get_bytes(&link).await?
        }
        SubtitleService::SubSource => {
            let id = &hit.reference;
            if !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
                return Err(RustStreamError::Parse("bad subtitle id".into()));
            }
            let headers = HashMap::from([("X-API-Key".into(), key.to_string())]);
            http.get_bytes_with(&format!("https://api.subsource.net/api/v1/subtitles/{id}/download"), &headers).await?
        }
    };
    if bytes.starts_with(b"PK") {
        unpack(&bytes, episode)
    } else {
        Ok(("srt".into(), bytes))
    }
}

const EXTENSIONS: [&str; 4] = ["srt", "ass", "ssa", "vtt"];
const MAX_SUBTITLE_BYTES: u64 = 10 * 1024 * 1024;

/// Take the subtitle out of a zip archive; in a season pack, the one for `episode`.
fn unpack(zip: &[u8], episode: Option<u32>) -> Result<(String, Vec<u8>), RustStreamError> {
    use std::io::Read;
    let bad = |e: zip::result::ZipError| RustStreamError::Parse(format!("bad subtitle archive: {e}"));
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(zip)).map_err(bad)?;
    let extension = |name: &str| {
        let lower = name.to_ascii_lowercase();
        EXTENSIONS.into_iter().find(|e| lower.ends_with(&format!(".{e}")))
    };
    let names: Vec<String> = archive.file_names().filter(|n| extension(n).is_some()).map(str::to_string).collect();
    let name = names
        .iter()
        .find(|n| episode.is_none_or(|e| names_episode(n, e)))
        .or(names.first())
        .ok_or_else(|| RustStreamError::NotFound("the archive holds no subtitle".into()))?;
    let mut out = Vec::new();
    // Limited, because a small archive can unpack to gigabytes.
    archive
        .by_name(name)
        .map_err(bad)?
        .take(MAX_SUBTITLE_BYTES)
        .read_to_end(&mut out)
        .map_err(|e| RustStreamError::Parse(e.to_string()))?;
    Ok((extension(name).unwrap_or("srt").into(), out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addic7ed_finds_the_episode_and_its_newest_finished_subtitles() {
        let q = SubtitleSearchQuery { query: "Dark Matter".into(), season: Some(1), episode: Some(2), ..Default::default() };
        let found = r#"<a href="/x"></a><a href="serie/Dark_Matter_(2024)/1/2/Trip">a</a><a href="serie/Dark_Matter/1/12/L">b</a><a href="serie/Dark_Matter/1/2/Two">c</a>"#;
        assert_eq!(addic7ed_page(found, &q), Some("serie/Dark_Matter/1/2/Two"));
        assert_eq!(addic7ed_page(found, &SubtitleSearchQuery { episode: Some(3), ..q }), None);

        let page = r#"<td class="NewsTitle"><img />Version KILLERS, Duration: 0.00</td>
            <td class="language">English<a></a></td><td><b>Completed</b></td><a href="/original/9/1"></a><a href="/updated/1/9/1"></a>
            <td class="language">English</td><td><b>45.10% Completed</b></td><a href="/original/9/2"></a>
            <td class="language">Dutch</td><td><b>Completed</b></td><a href="/original/9/3"></a>
            <td class="NewsTitle">Popular Shows</td>"#;
        let hits = parse_addic7ed_hits(page, "en");
        assert_eq!(hits.len(), 1);
        assert_eq!((hits[0].release.as_str(), hits[0].reference.as_str()), ("KILLERS", "https://www.addic7ed.com/updated/1/9/1"));
    }

    /// Talks to the real site.
    #[tokio::test]
    #[ignore]
    async fn addic7ed_live() {
        let http = HttpClient::new(Default::default()).unwrap();
        let q = SubtitleSearchQuery {
            query: "Dark Matter".into(),
            lang: Some("en".into()),
            season: Some(1),
            episode: Some(2),
            ..Default::default()
        };
        let hits = search_subtitles(&http, SubtitleService::Addic7ed, "", &q).await.unwrap();
        println!("{hits:#?}");
        let (ext, bytes) = download_subtitle(&http, &hits[0], "", Some(2)).await.unwrap();
        assert_eq!(ext, "srt");
        assert!(parse_srt(&String::from_utf8_lossy(&bytes)).unwrap().len() > 100);
    }

    #[test]
    fn parses_srt_and_converts_to_webvtt() {
        let srt = "1\r\n00:00:01,500 --> 00:00:04,000\r\nHello world\r\n\r\n2\r\n00:00:05,000 --> 00:00:07,250\r\nLine two\r\n";
        let cues = parse_srt(srt).unwrap();
        assert_eq!(cues.len(), 2);
        assert_eq!(cues[0].start_ms, 1500);
        assert_eq!(cues[0].end_ms, 4000);
        assert_eq!(cues[0].text, "Hello world");

        let vtt = srt_to_vtt(srt).unwrap();
        assert!(vtt.starts_with("WEBVTT"));
        assert!(vtt.contains("00:00:01.500 --> 00:00:04.000"));
    }

    #[test]
    fn srt_keeps_blank_lines_in_text_and_ignores_coordinates() {
        let srt = "1\n00:00:01,000 --> 00:00:02,000 X1:10 X2:20\nHello\n\n- there\n\n2\n00:00:03,000 --> 00:00:04,000\nBye\n";
        let cues = parse_srt(srt).unwrap();
        assert_eq!(cues.len(), 2);
        assert_eq!(cues[0].end_ms, 2000);
        assert_eq!(cues[0].text, "Hello\n- there");
        assert_eq!(cues[1].text, "Bye");
    }

    #[test]
    fn subdl_search_url_encodes_title_and_keeps_episode() {
        let url = subdl_search_url(
            "k",
            &SubtitleSearchQuery {
                query: "Tom & Jerry #1".into(),
                season: Some(2),
                episode: Some(3),
                ..Default::default()
            },
        );
        assert!(url.ends_with("?api_key=k&film_name=Tom+%26+Jerry+%231&season_number=2&episode_number=3"));
    }

    #[test]
    fn parses_subdl_json_response() {
        let raw = r#"{"status":true,"subtitles":[{"release_name":"Movie.1080p","lang":"en","url":"/subtitle/123.zip"}]}"#;
        let files = parse_subdl_response(raw).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].lang, "en");
        assert_eq!(files[0].url, "https://dl.subdl.com/subtitle/123.zip");
    }

    #[test]
    fn reads_each_services_results() {
        let v = parse(r#"{"data":[{"attributes":{"language":"en","release":"Show.S01E02","files":[{"file_id":77}]}}]}"#).unwrap();
        assert_eq!(parse_opensubtitles_hits(&v)[0].reference, "77");
        let v = parse(r#"{"subtitles":[{"release_name":"R","lang":"EN","url":"/subtitle/1.zip"},{"name":"x","url":"http://evil.test/"}]}"#).unwrap();
        let hits = parse_subdl_hits(&v);
        assert_eq!((hits.len(), hits[0].reference.as_str()), (1, "https://dl.subdl.com/subtitle/1.zip"));
        let v = parse(r#"{"data":[{"subtitleId":5,"releaseInfo":["A","B"]}]}"#).unwrap();
        assert_eq!(parse_subsource_hits(&v, "en")[0].release, "A");
    }

    #[test]
    fn unpacks_the_right_episode_of_a_season_pack() {
        use std::io::Write;
        let mut w = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        for (name, body) in [("readme.txt", "no"), ("Show.S01E01.srt", "one"), ("Show.S01E12.ASS", "twelve")] {
            w.start_file(name, zip::write::SimpleFileOptions::default()).unwrap();
            w.write_all(body.as_bytes()).unwrap();
        }
        let zip = w.finish().unwrap().into_inner();
        assert_eq!(unpack(&zip, Some(12)).unwrap(), ("ass".into(), b"twelve".to_vec()));
        assert_eq!(unpack(&zip, None).unwrap(), ("srt".into(), b"one".to_vec()));
        assert!(names_episode("Show.S01E02.1080p", 2) && names_episode("Show Season 1", 3));
        assert!(!names_episode("Show.S01E02.1080p", 1));
    }
}
