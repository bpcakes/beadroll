use super::details::DetailsError;
use super::fixtures::{ev_id, plain_fyi, rep};
use super::{
    BOARD_MAX_EVENT_BYTES, EncodeError, MessageDetails, QuestionOption, encode_board_event,
    extract_mentions,
};

fn question() -> MessageDetails {
    let mut details = MessageDetails::default();
    for (key, label) in [("send", "Send preview"), ("hold", "Wait for QA")] {
        details.options.push(QuestionOption {
            key: key.to_owned(),
            label: label.to_owned(),
        });
    }
    details.recommend = Some("hold".to_owned());
    details
}

#[test]
fn choices_round_trip_in_an_exact_readable_suffix_without_generating_mentions() {
    let mut details = question();
    details.options[0].label = "Send \"α\" to @all\n@sam 👩‍💻 = \\u0040".to_owned();
    let text = "@bob, release?\n";
    let body = details.append_to(text.to_owned()).unwrap();
    assert_eq!(
        body,
        concat!(
            "@bob, release?\n\n\n[bead board v1]\n",
            r#"option send "Send \"α\" to \u0040all\n\u0040sam 👩‍💻 = \\u0040""#,
            "\noption hold \"Wait for QA\"\nrecommend hold\n[/bead board]"
        )
    );
    assert_eq!(extract_mentions(&body), ["bob"]);
    assert_eq!(MessageDetails::parse(&body), Some((text, details)));
    assert_eq!(MessageDetails::default().append_to(body.clone()), Ok(body));
}

#[test]
fn only_the_complete_canonical_block_is_decoded() {
    let details = question();
    let body = details.append_to("Choose".to_owned()).unwrap();
    for invalid in [
        "option send \"Send preview\"\noption hold \"Wait for QA\"".to_owned(),
        body.replace("v1", "v2"),
        body.replace("recommend hold", "recommend release"),
        body.replace("recommend hold", "recommend hold\nrecommend send"),
        body.replace("option hold", "option send"),
        body.replace("option hold", "option Hold"),
        body.replace("option hold", "unknown future field\noption hold"),
        body.replace("option hold", "option  hold"),
        body.replace("Send preview", "@all"),
        body.replace("Send preview", "\\u0053end preview"),
        body.replace("Send preview", "bad\\q"),
        body.replace("\"Wait for QA\"", "null"),
        body.replace("Wait for QA", " "),
        body.replace("Wait for QA", &"€".repeat(171)),
        body.replace("option hold \"Wait for QA\"\n", ""),
        body.replace("option send \"Send preview\"\n", ""),
        body.replace("\n", "\r\n"),
        format!("{body}\n"),
        format!("{body}\nmore"),
        format!("{body}{body}"),
    ] {
        assert!(MessageDetails::parse(&invalid).is_none(), "{invalid:?}");
    }
    assert_eq!(details.append_to(body), Err(DetailsError::ExistingBlock));
}

#[test]
fn incomplete_and_malformed_blocks_are_literal_even_before_a_valid_suffix() {
    let details = question();
    for text in [
        "Example\n\n[bead board v1]\nWhat next?",
        "Example\n\n[bead board v1]\nunknown future field\n[/bead board]",
        "Example\n\n[bead board v1]\noption send \"Send preview\"\n[/bead board]\nmore",
    ] {
        assert!(MessageDetails::parse(text).is_none());
        let body = details.append_to(text.to_owned()).unwrap();
        assert_eq!(MessageDetails::parse(&body), Some((text, details.clone())));
        let embedded = format!("{body}\nexample continued");
        assert_eq!(
            details.append_to(embedded),
            Err(DetailsError::ExistingBlock)
        );
    }
}

#[test]
fn recommended_options_need_visible_content_beyond_whitespace_and_zero_width_marks() {
    let mut details = question();
    for label in ["\u{200b}", "\u{200d}", " \u{301}\u{fe0f}\t", "\u{feff}\x1b"] {
        details.options[1].label = label.to_owned();
        assert_eq!(details.validate(), Err(DetailsError::Label), "{label:?}");
    }
    for label in ["東京", "👩‍💻", "e\u{301}", "\x1b[31mYes\nnow"] {
        details.options[1].label = label.to_owned();
        let body = details.append_to("Choose".to_owned()).unwrap();
        assert_eq!(
            MessageDetails::parse(&body),
            Some(("Choose", details.clone()))
        );
    }
}

#[test]
fn nine_options_at_key_and_label_limits_fit_even_with_escaped_labels() {
    let mut details = MessageDetails::default();
    for n in 1..=9 {
        details.options.push(QuestionOption {
            key: format!("option_{n:025}"),
            label: "@".repeat(512),
        });
    }
    let encoded = details.append_to("Pick".to_owned()).unwrap();
    assert_eq!(
        MessageDetails::parse(&encoded),
        Some(("Pick", details.clone()))
    );
    details.options[0].key.push('0');
    assert_eq!(details.append_to("Pick".to_owned()), Err(DetailsError::Key));
    details.options.push(details.options[0].clone());
    assert_eq!(
        details.append_to("Pick".to_owned()),
        Err(DetailsError::Count)
    );
}

#[test]
fn options_count_toward_the_encoded_event_limit_including_the_final_newline() {
    let details = question();
    let encode = |padding: &str| {
        let body = details.append_to(format!("Pick{padding}")).unwrap();
        let event = plain_fyi(
            ev_id(100, 1),
            (rep("abcd1234"), "alice"),
            vec![],
            "qa",
            &body,
        );
        encode_board_event(&event)
    };
    let room = BOARD_MAX_EVENT_BYTES - encode("").unwrap().len();
    let mut padding = "\0".repeat(room / 6);
    padding.push_str(&"x".repeat(room % 6));
    let exact = encode(&padding).unwrap();
    assert_eq!(exact.len(), BOARD_MAX_EVENT_BYTES);
    assert_eq!(exact.last(), Some(&b'\n'));
    padding.push('x');
    assert_eq!(
        encode(&padding),
        Err(EncodeError::LineTooLarge {
            len: BOARD_MAX_EVENT_BYTES + 1,
            max: BOARD_MAX_EVENT_BYTES
        })
    );
}

#[test]
fn link_blocks_require_canonical_order_bounded_unique_targets_and_no_mentions() {
    use super::{BoardLink, details::MAX_LINKS};
    const PAIR: &str = "team/01a1498a-18af-7aca-88bf-3c1e02664c46";
    for mut details in [MessageDetails::default(), question()] {
        details.links.push(BoardLink::issue_ref(PAIR).unwrap());
        for n in 1..MAX_LINKS {
            details.links.push(
                BoardLink::pull_request(&format!("https://example.org/o/r/pull/{n}")).unwrap(),
            );
        }
        let body = details.append_to("Question".to_owned()).unwrap();
        assert_eq!(
            MessageDetails::parse(&body),
            Some(("Question", details.clone()))
        );
        assert!(extract_mentions(&body).is_empty());
        let other = BoardLink::parse(&format!("issue {PAIR} old-id")).unwrap();
        details.links.push(other);
        assert_eq!(details.validate(), Err(DetailsError::LinkCount));
        details.links.remove(1);
        assert_eq!(details.validate(), Err(DetailsError::DuplicateLink));
    }
    let body = format!(
        "Body\n\n[bead board v1]\nissue {PAIR}\noption a \"A\"\noption b \"B\"\n[/bead board]"
    );
    assert!(MessageDetails::parse(&body).is_none());
}
