use super::*;
use plx_owp::json::Text;
use std::cell::RefCell;

fn item(json: &str) -> Metadata {
    let json = format!(r#"{{"MediaContainer":{{"size":1,"Metadata":[{json}]}}}}"#);
    let mut container = serde_json::from_slice::<plx_plex::plex::Envelope>(json.as_bytes()).expect("parse").media_container;
    container.metadata.remove(0)
}


fn text(value: &str) -> Json { Json::Str(Text::new(value)) }

fn object(members: &[(&str, Json)]) -> Json {
    Json::Object(members.iter().map(|(name, value)| (Text::new(name), value.clone())).collect())
}

fn movie_descriptor() -> Json {
    object(&[("kind", text("movie")), ("title", text("Example")), ("year", Json::Int(2001)), ("ids", object(&[("tmdb", text("603"))]))])
}

#[derive(Default)]
struct Shelf {
    servers: Vec<&'static str>,
    items: Vec<(&'static str, &'static str, String)>,
    find: Vec<(&'static str, Option<Vec<String>>)>,
    asked: RefCell<Vec<String>>,
}

impl Library for Shelf {
    fn servers(&self) -> Vec<String> { self.servers.iter().map(|s| (*s).to_owned()).collect() }
    fn item(&self, machine: &str, rating_key: &str) -> Option<Metadata> {
        self.asked.borrow_mut().push(format!("item {machine} {rating_key}"));
        self.items.iter().find(|(m, k, _)| *m == machine && *k == rating_key).map(|(_, _, json)| item(json))
    }
    fn find(&self, machine: &str, _query: &Query) -> Result<Vec<Metadata>, ()> {
        self.asked.borrow_mut().push(format!("find {machine}"));
        match self.find.iter().find(|(m, _)| *m == machine) {
            Some((_, Some(rows))) => Ok(rows.iter().map(|json| item(json)).collect()),
            Some((_, None)) => Err(()),
            None => Ok(Vec::new()),
        }
    }
}

fn row_json(key: &str, versions: &[(i64, &[(i64, i64, &str)])]) -> String {
    let versions: Vec<String> = versions.iter().map(|(id, parts)| {
        let parts: Vec<String> = parts.iter().map(|(duration, size, file)| format!(r#"{{"id":{id}9,"duration":{duration},"size":{size},"file":"{file}"}}"#)).collect();
        format!(r#"{{"id":{id},"Part":[{}]}}"#, parts.join(","))
    }).collect();
    format!(r#"{{"ratingKey":"{key}","type":"movie","guid":"nuvio://movie/tmdb:603","title":"Example","year":2001,"Media":[{}]}}"#, versions.join(","))
}

fn references(resolution: &Resolution) -> Vec<String> {
    resolution.answer.as_ref().map(|found| found.iter().map(|c| c.reference.clone()).collect()).unwrap_or_default()
}

#[test]
fn a_descriptor_is_matched_by_nuvio_guid_and_offers_each_version() {
    let row = row_json("11", &[(101, &[(5_400_000, 10, "/a/Example.mkv")]), (102, &[(5_400_000, 20, "/b/Example.mkv")])]);
    let shelf = Shelf { servers: vec!["m1"], find: vec![("m1", Some(vec![row]))], ..Shelf::default() };
    let resolution = resolve(&movie_descriptor(), &shelf);
    assert_eq!(references(&resolution), vec!["m1:11:101".to_owned(), "m1:11:102".to_owned()]);
    assert_eq!(resolution.via, Some(Via::Guid));
}

#[test]
fn a_single_part_version_carries_size_and_name_and_each_playable_version_has_parts() {
    let row = item(&row_json("11", &[(101, &[(5_400_000, 10, "/a/Example.mkv")]), (102, &[(3_000_000, 10, "/b/x.cd1.mkv"), (2_400_000, 10, "/b/x.cd2.mkv")])]));
    let found = candidates("m1", &row, None);
    assert_eq!(found.len(), 2);
    assert_eq!((found[0].size_bytes, found[0].name.clone()), (Some(10), Some("Example.mkv".to_owned())));
    assert_eq!(found[1].name, None);
    let parts: BTreeMap<String, Vec<i64>> = version_parts("m1", &row).into_iter().collect();
    assert_eq!(parts["m1:11:101"], vec![1019]);
    assert_eq!(parts["m1:11:102"], vec![1029, 1029]);
}

#[test]
fn a_server_that_does_not_answer_is_an_error_only_when_nothing_was_found() {
    let silent = Shelf { servers: vec!["m1", "m2"], find: vec![("m1", None), ("m2", Some(vec![]))], ..Shelf::default() };
    assert!(resolve(&movie_descriptor(), &silent).answer.is_err());
    let partial = Shelf {
        servers: vec!["m1", "m2"],
        find: vec![("m1", None), ("m2", Some(vec![row_json("21", &[(201, &[(5_400_000, 30, "/c/x.mkv")])])]))],
        ..Shelf::default()
    };
    let resolution = resolve(&movie_descriptor(), &partial);
    assert_eq!(references(&resolution), vec!["m2:21:201".to_owned()]);
    assert_eq!(resolution.unanswered, 1);
}

#[test]
fn references_round_trip_and_anything_else_is_refused() {
    assert_eq!(parse_reference("m1:11:102"), Some(("m1", "11", 102)));
    for reference in ["m1:abc:1", "m1:11:x", ":11:1", "11:1", "m1:11:"] {
        assert_eq!(parse_reference(reference), None, "{reference}");
    }
}

#[test]
fn a_movie_is_described_with_its_nuvio_id_year_version_length_and_file_hints() {
    let row = item(r#"{"ratingKey":"11","type":"movie","guid":"nuvio://movie/tmdb:603","title":"Example\tTitle\u200e","year":2001,
        "Guid":[{"id":"imdb://tt0000001"}],
        "Media":[{"id":101,"Part":[{"id":1011,"duration":3000,"size":10,"file":"/a/Example.cd1.mkv"},{"id":1012,"duration":2000,"size":15,"file":"/a/Example.cd2.mkv"}]}]}"#);
    let media = describe(&row, None, row.media.first(), Some(9)).expect("a descriptor");
    let expected = plx_owp::json::read(r#"{"kind":"movie","title":"Example Title","year":2001,"ids":{"imdb":"tt0000001","tmdb":"603"},"durationMs":5000,"file":{"sizeBytes":25}}"#).unwrap().value;
    assert_eq!(media, expected);
}

#[test]
fn an_episode_is_described_through_its_show() {
    let episode = item(r#"{"ratingKey":"51","type":"episode","guid":"nuvio://episode/ep1","title":"Pilot","year":2010,"index":2,"parentIndex":1,"grandparentRatingKey":"41","grandparentTitle":"Example Show",
        "Guid":[{"id":"imdb://tt0000020"}],"Media":[{"id":510,"Part":[{"id":5101,"size":30,"file":"/s/Example.S01E02.mkv"}]}]}"#);
    let show = item(r#"{"ratingKey":"41","type":"show","guid":"nuvio://show/tmdb:70001","title":"Example Show","year":2010}"#);
    let media = describe(&episode, Some(&show), episode.media.first(), Some(1_500_000)).expect("a descriptor");
    let expected = plx_owp::json::read(r#"{"kind":"episode","title":"Pilot","ids":{"imdb":"tt0000020"},"series":{"title":"Example Show","year":2010,"ids":{"tmdb":"70001"}},"season":1,"episode":2,"durationMs":1500000,"file":{"sizeBytes":30,"name":"Example.S01E02.mkv"}}"#).unwrap().value;
    assert_eq!(media, expected);
}

#[test]
fn a_missing_length_asks_for_a_probe_and_probe_reads_the_item_again() {
    let row = item(&row_json("11", &[(101, &[(0, 10, "/a/x.mkv")]), (102, &[(0, 20, "/b/x.mkv")])]));
    let found = candidates("m1", &row, None);
    assert_eq!(found.iter().map(|c| (c.duration_ms, c.probe)).collect::<Vec<_>>(), vec![(None, true), (None, true)]);
    let shelf = Shelf { servers: vec!["m1"], items: vec![("m1", "11", row_json("11", &[(101, &[(0, 10, "/a/x.mkv")]), (102, &[(0, 20, "/b/x.mkv")])]))], ..Shelf::default() };
    assert_eq!(probe("m1:11:101", &shelf), None);
    assert_eq!(probe("m1:11:103", &shelf), None);
}

#[test]
fn protocol_text_folds_blanks_and_drops_control_and_direction_marks() {
    assert_eq!(descriptor_text("  A \t\n B\u{200e} "), Some("A B".to_owned()));
    assert_eq!(descriptor_text("\u{202a}\u{0007}"), None);
    assert_eq!(describe_line(3, true), "watchparty: describe #3: descriptor built");
    assert_eq!(describe_line(4, false), "watchparty: describe #4: descriptor refused");
}
