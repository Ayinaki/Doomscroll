use doomscroll::feed::{fetch_foryou, fetch_recommend_batch, parse_foryou, parse_recommend};
use doomscroll::model::FeedItem;
use serde_json::{json, Value};

const FIXTURE: &str = include_str!("fixtures/foryou.html");

fn page_with_raw_json(json_text: &str) -> String {
    format!(
        r#"<html><head><script type="application/json" id="__UNIVERSAL_DATA_FOR_REHYDRATION__">{}</script></head><body></body></html>"#,
        json_text
    )
}

fn page_with_items(items: Value) -> String {
    let root = json!({
        "__DEFAULT_SCOPE__": {
            "webapp.foryou.video": { "itemList": items }
        }
    });
    page_with_raw_json(&root.to_string())
}

#[test]
fn fixture_parses_both_seed_items() {
    let items = parse_foryou(FIXTURE);
    assert!(
        items.len() >= 2,
        "expected at least 2 items, got {}",
        items.len()
    );
    assert_eq!(items[0].id, "7718335474737122581");
    assert_eq!(items[1].id, "7717786938740182293");
}

#[test]
fn fixture_first_item_fields() {
    let items = parse_foryou(FIXTURE);
    let first = &items[0];

    assert_eq!(first.author, "miss_graine");
    assert!(!first.author.starts_with('@'));
    assert_eq!(first.nickname, "Poliňĸä🎀");
    assert!(first.play_url.starts_with("https://"));
    assert!(first.play_url.contains("tiktokcdn"));
    assert!(first.likes > 0);
    assert!(first.duration_secs > 0.0);
    assert_eq!(first.likes, 13_700);
    assert_eq!(first.comments, 22);
    assert_eq!(first.shares, 194);
    assert_eq!(first.plays, 377_100);
    assert_eq!(first.duration_secs, 6.0);
    assert_eq!(first.music_title, "оригинальный звук");
    assert_eq!(first.play_url, first.play_url.trim());
    assert!(first.sec_uid.starts_with("MS4wLjAB"), "secUid is parsed from the author");
    assert!(!first.sec_uid.is_empty());
    assert!(!first.digged);
    assert!(!first.collected);

    let second = &items[1];
    assert_eq!(second.author, "epixio");
    assert!(second.likes > 0);
    assert!(second.duration_secs > 0.0);
    assert!(second.play_url.starts_with("https://"));
    assert!(second.play_url.contains("tiktokcdn"));
}

#[test]
fn fixture_play_url_is_h264_not_h265() {
    let items = parse_foryou(FIXTURE);

    // h264 entries in the fixture: "lowest_540_0" for item 1 and "lower_540_0" for item 2.
    // Every h265 entry for these items is served from a .../media-video-hvc1/ path or has
    // a different CDN path prefix; the h264 URLs carry mime_type=video_mp4.
    let first = &items[0];
    assert!(first.play_url.contains("mime_type=video_mp4"));
    assert!(!first.play_url.to_ascii_lowercase().contains("hvc1"));
    assert!(first
        .play_url
        .starts_with("https://v16-webapp.tiktokcdn-eu.com/23d7e95ce22adebabba0edc208313b93/"));

    let second = &items[1];
    assert!(second.play_url.contains("mime_type=video_mp4"));
    assert!(!second.play_url.to_ascii_lowercase().contains("hvc1"));
    assert!(second
        .play_url
        .starts_with("https://v16-webapp.tiktokcdn-eu.com/8f5322b2990433b28563dd47ef958922/"));
}

#[test]
fn interaction_state_and_sec_uid_are_parsed() {
    let html = page_with_items(json!([{
        "id": "42",
        "author": { "uniqueId": "alice", "secUid": "MS4wLjABAAAA" },
        "digged": true,
        "collected": true,
        "video": { "playAddr": "https://cdn.example/v.mp4" }
    }]));
    let items = parse_foryou(&html);
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].sec_uid, "MS4wLjABAAAA");
    assert!(items[0].digged);
    assert!(items[0].collected);
}

#[test]
fn malformed_html_returns_empty_without_panicking() {
    let cases = [
        "",
        "not html at all",
        "<html><body><p>__UNIVERSAL_DATA_FOR_REHYDRATION__</p></body></html>",
        r#"<html><script src="app.js"></script></html>"#,
        r#"<html><script id="other" type="application/json">{"__DEFAULT_SCOPE__":{}}</script></html>"#,
        r#"<html><script id="__UNIVERSAL_DATA_FOR_REHYDRATION__" type="application/json">{not json</script></html>"#,
        r#"<html><script id="__UNIVERSAL_DATA_FOR_REHYDRATION__" type="application/json">{}</script></html>"#,
        r#"<html><script id="__UNIVERSAL_DATA_FOR_REHYDRATION__" type="application/json">[]</script></html>"#,
        r#"<html><script id="__UNIVERSAL_DATA_FOR_REHYDRATION__" type="application/json">{"__DEFAULT_SCOPE__":{"webapp.foryou.video":{"itemList":"nope"}}}</script></html>"#,
        r#"<html><script id="__UNIVERSAL_DATA_FOR_REHYDRATION__" type="application/json">{"__DEFAULT_SCOPE__":{}}</script>"#,
        r#"<html><script id="__UNIVERSAL_DATA_FOR_REHYDRATION__" type="application/json">{"__DEFAULT_SCOPE__":{}}"#,
        r#"<html><script id="__UNIVERSAL_DATA_FOR_REHYDRATION__" type="application/json"></script></html>"#,
    ];
    for html in cases {
        let items = parse_foryou(html);
        assert!(items.is_empty(), "expected no items for input: {html}");
    }
}

#[test]
fn h264_bitrate_selection_fallback_and_skipping() {
    let addr = |url: &str| json!({ "UrlList": [url] });
    let items_json = json!([
        {
            "id": 12345,
            "desc": "hello",
            "author": { "uniqueId": "@alice", "nickname": "Alice" },
            "stats": { "diggCount": "42", "commentCount": 7, "playCount": "1000" },
            "music": { "title": "song" },
            "video": {
                "duration": 12.5,
                "playAddr": "https://fallback.example/v.mp4",
                "bitrateInfo": [
                    { "GearName": "adapt_1080_1", "CodecType": "h265_hvc1", "Bitrate": 9999999, "PlayAddr": addr("https://h265.example/v.mp4") },
                    { "GearName": "h264_720_0", "CodecType": "h264", "Bitrate": 100, "PlayAddr": addr("https://h264-low.example/v.mp4") },
                    { "GearName": "h264_720_1", "CodecType": "H264", "Bitrate": 500, "PlayAddr": addr("https://h264-high.example/v.mp4") },
                    { "GearName": "h264_1080_1", "CodecType": "h264", "Bitrate": 900, "PlayAddr": { "UrlList": [] } },
                    { "GearName": "h264_bad_1", "CodecType": "h264", "Bitrate": 800, "PlayAddr": addr("ftp://bad.example/v.mp4") }
                ]
            }
        },
        { "id": "no-video", "desc": "x" },
        {
            "id": "only-h265-and-empty-playaddr",
            "video": {
                "playAddr": "",
                "bitrateInfo": [
                    { "CodecType": "h265_hvc1", "Bitrate": 10, "PlayAddr": addr("https://h265.example/v.mp4") }
                ]
            }
        },
        {
            "id": "fallback-no-h264",
            "video": {
                "duration": "9",
                "playAddr": "http://fallback.example/v.mp4",
                "bitrateInfo": [
                    { "CodecType": "h265_hvc1", "Bitrate": 10, "PlayAddr": addr("https://h265.example/v.mp4") }
                ]
            }
        },
        {
            "id": "fallback-h264-unusable",
            "video": {
                "playAddr": "https://fallback2.example/v.mp4",
                "bitrateInfo": [
                    { "CodecType": "h264", "Bitrate": 50, "PlayAddr": addr("ftp://bad.example/v.mp4") }
                ]
            }
        },
        { "id": "no-http-url", "video": { "playAddr": "ftp://x.example/v.mp4" } },
        {
            "id": "tie-break-gear",
            "video": {
                "playAddr": "https://never-used.example/v.mp4",
                "bitrateInfo": [
                    { "GearName": "lowest_540_0", "CodecType": "h264", "Bitrate": 300, "PlayAddr": addr("https://gear-540.example/v.mp4") },
                    { "GearName": "lower_720_0", "CodecType": "h264", "Bitrate": 300, "PlayAddr": addr("https://gear-720.example/v.mp4") }
                ]
            }
        }
    ]);

    let items = parse_foryou(&page_with_items(items_json));
    let ids: Vec<&str> = items.iter().map(|i| i.id.as_str()).collect();
    assert_eq!(
        ids,
        vec!["12345", "fallback-no-h264", "fallback-h264-unusable", "tie-break-gear"]
    );

    let first: &FeedItem = &items[0];
    assert_eq!(first.desc, "hello");
    assert_eq!(first.author, "alice");
    assert_eq!(first.nickname, "Alice");
    assert_eq!(first.likes, 42);
    assert_eq!(first.comments, 7);
    assert_eq!(first.shares, 0);
    assert_eq!(first.plays, 1000);
    assert_eq!(first.duration_secs, 12.5);
    assert_eq!(first.music_title, "song");
    assert_eq!(first.play_url, "https://h264-high.example/v.mp4");

    assert_eq!(items[1].play_url, "http://fallback.example/v.mp4");
    assert_eq!(items[1].duration_secs, 9.0);
    assert_eq!(items[1].likes, 0);
    assert_eq!(items[2].play_url, "https://fallback2.example/v.mp4");
    assert_eq!(items[3].play_url, "https://gear-720.example/v.mp4");
}

#[test]
fn script_tag_variants_and_decoy_scripts() {
    let good = json!({
        "__DEFAULT_SCOPE__": {
            "webapp.foryou.video": {
                "itemList": [{
                    "id": "1",
                    "author": { "uniqueId": "bob" },
                    "video": { "playAddr": "https://cdn.example/v.mp4" }
                }]
            }
        }
    })
    .to_string();

    // Decoy script that mentions the id in its body, then the real tag with attributes
    // in a different order and single quotes.
    let html = format!(
        "<html><script>var s = 'id=\"__UNIVERSAL_DATA_FOR_REHYDRATION__\"';</script>\
         <script type='application/json' data-x='a>b' id = '__UNIVERSAL_DATA_FOR_REHYDRATION__'>{good}</script></html>"
    );
    let items = parse_foryou(&html);
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].id, "1");
    assert_eq!(items[0].author, "bob");
    assert_eq!(items[0].play_url, "https://cdn.example/v.mp4");

    // <scripting> is not a script tag; the real script after it must still be found.
    let html = format!(
        "<html><scripting>noise</scripting><script id=\"__UNIVERSAL_DATA_FOR_REHYDRATION__\">{good}</script></html>"
    );
    let items = parse_foryou(&html);
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].play_url, "https://cdn.example/v.mp4");
}

#[test]
fn recommend_response_parses_video_items_and_skips_photo_posts() {
    let response = json!({
        "status_code": 0,
        "hasMore": true,
        "itemList": [
            {
                "id": "7001",
                "desc": "video post",
                "author": { "uniqueId": "@carol", "nickname": "Carol" },
                "stats": { "diggCount": 5, "commentCount": 1, "shareCount": 2, "playCount": 900 },
                "music": { "title": "tune" },
                "imagePost": null,
                "video": {
                    "duration": 15,
                    "playAddr": "https://cdn.example/fallback.mp4",
                    "bitrateInfo": [
                        { "GearName": "h265_1080_0", "CodecType": "h265_hvc1", "Bitrate": 999, "PlayAddr": { "UrlList": ["https://cdn.example/h265.mp4"] } },
                        { "GearName": "h264_720_0", "CodecType": "h264", "Bitrate": 100, "PlayAddr": { "UrlList": ["https://cdn.example/good.mp4"] } }
                    ]
                }
            },
            {
                "id": "photo-null-video",
                "desc": "photo post",
                "imagePost": { "images": [] },
                "video": null
            },
            {
                "id": "photo-with-video-object",
                "desc": "photo post that still carries a video object",
                "imagePost": { "images": [] },
                "video": { "playAddr": "https://cdn.example/photo.mp4", "bitrateInfo": [] }
            },
            {
                "id": "null-video",
                "desc": "video missing",
                "video": null
            },
            {
                "id": 7002,
                "desc": "second video",
                "author": { "uniqueId": "dave", "nickname": "Dave" },
                "video": { "duration": "8", "playAddr": "https://cdn.example/second.mp4" }
            }
        ]
    });

    let items = parse_recommend(&response);
    let ids: Vec<&str> = items.iter().map(|i| i.id.as_str()).collect();
    assert_eq!(ids, vec!["7001", "7002"]);

    let first: &FeedItem = &items[0];
    assert_eq!(first.desc, "video post");
    assert_eq!(first.author, "carol");
    assert_eq!(first.nickname, "Carol");
    assert_eq!(first.likes, 5);
    assert_eq!(first.comments, 1);
    assert_eq!(first.shares, 2);
    assert_eq!(first.plays, 900);
    assert_eq!(first.duration_secs, 15.0);
    assert_eq!(first.music_title, "tune");
    assert_eq!(first.play_url, "https://cdn.example/good.mp4");

    assert_eq!(items[1].play_url, "https://cdn.example/second.mp4");
    assert_eq!(items[1].duration_secs, 8.0);
}

#[test]
fn recommend_without_item_list_parses_to_empty() {
    for response in [
        json!({ "status_code": 0 }),
        json!({ "itemList": "nope" }),
        json!({ "itemList": [] }),
        json!(null),
    ] {
        assert!(parse_recommend(&response).is_empty());
    }
}

#[test]
#[ignore = "hits live tiktok endpoints"]
fn live_recommend_batch_returns_items() {
    let seed = fetch_foryou().expect("seed feed should load");
    assert!(!seed.is_empty(), "seed feed should not be empty");

    let batch = fetch_recommend_batch().expect("recommend batch should load");
    assert!(!batch.is_empty(), "expected at least 1 recommend item");
    assert!(
        batch
            .iter()
            .any(|item| !item.play_url.is_empty() && item.play_url.starts_with("https://")),
        "expected at least one item with an https play_url, got {:?}",
        batch.iter().map(|i| &i.play_url).collect::<Vec<_>>()
    );
}
