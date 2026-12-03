use super::*;

const KEY: RefKey = [7; REF_KEY_LEN];
const TS: i64 = 1_700_000_000_000;

fn reference(index: usize) -> MessageRef {
    let mut k = KEY;
    k[..8].copy_from_slice(&(index as u64).to_be_bytes());
    MessageRef {
        k,
        ts: TS + index as i64,
    }
}

fn plain(body: &str) -> Message {
    Message {
        ts: TS,
        n: "Alice".into(),
        h: None,
        b: body.into(),
        k: None,
        second_hand: false,
        edited: None,
    }
}

fn full() -> Message {
    Message {
        ts: TS + 1,
        n: "Bob \"the\" <b>\\ builder".into(),
        h: Some("ab".repeat(20)),
        b: "<p>line one\nline\ttwo</p> \"quoted\" \\ ünï".into(),
        k: Some("0123456789abcdef".into()),
        second_hand: true,
        edited: Some(Edited {
            at: TS + 5,
            k: KEY,
            rev: 3,
        }),
    }
}

/// A document written entry by entry, for what the encoders never produce.
fn doc(write: impl FnOnce(&mut Writer) -> bovnar::Result<()>) -> Vec<u8> {
    document(write).expect("the test document is valid")
}

fn text_doc(text: &str) -> Vec<u8> {
    text.as_bytes().to_vec()
}

fn request_roundtrip(request: Request) {
    let bytes = encode_request(&request);
    assert!(!bytes.is_empty() && bytes.len() <= MAX_FRAME);
    assert_eq!(decode_request(&bytes), Ok(request));
}

fn answer_roundtrip(answer: Answer) {
    for last in [false, true] {
        let bytes = encode_answer(&answer, last);
        assert!(!bytes.is_empty() && bytes.len() <= MAX_FRAME);
        assert_eq!(
            decode_answer(&bytes),
            Ok(AnswerFrame {
                answer: answer.clone(),
                last
            })
        );
    }
}

#[test]
fn every_request_roundtrips() {
    request_roundtrip(Request::List {
        channel: 3,
        before: TS,
        after: None,
        limit: 500,
        dir: Dir::Back,
    });
    request_roundtrip(Request::List {
        channel: u32::MAX,
        before: i64::MAX,
        after: Some(0),
        limit: 1,
        dir: Dir::Fwd,
    });
    request_roundtrip(Request::Get {
        channel: 0,
        refs: Vec::new(),
    });
    request_roundtrip(Request::Get {
        channel: 9,
        refs: (0..MAX_LIST).map(reference).collect(),
    });
    let mut hash = [0; 32];
    for (index, byte) in hash.iter_mut().enumerate() {
        *byte = (index as u8).wrapping_mul(9);
    }
    request_roundtrip(Request::Blob {
        channel: 4,
        hash,
        size: MAX_BLOB as u32,
    });
    request_roundtrip(Request::Proof { macs: Vec::new() });
    request_roundtrip(Request::Proof {
        macs: (0..MAX_PROOFS).map(|index| [index as u8; 32]).collect(),
    });
    request_roundtrip(Request::Unsupported);
}

#[test]
fn every_answer_roundtrips() {
    answer_roundtrip(Answer::Refs {
        more: false,
        floor: None,
        refs: Vec::new(),
    });
    answer_roundtrip(Answer::Refs {
        more: true,
        floor: Some(TS - 7),
        refs: (0..MAX_LIST).map(reference).collect(),
    });
    answer_roundtrip(Answer::Msgs {
        messages: Vec::new(),
    });
    answer_roundtrip(Answer::Msgs {
        messages: vec![plain("hi"), full(), plain("")],
    });
    answer_roundtrip(Answer::Blob {
        bytes: (0..MAX_BLOB).map(|index| index as u8).collect(),
    });
    answer_roundtrip(Answer::Chal { nonce: [9; 16] });
    for why in [
        DenyReason::NotAllowed,
        DenyReason::Locked,
        DenyReason::Rate,
        DenyReason::Busy,
        DenyReason::TooLarge,
        DenyReason::UseV1,
        DenyReason::Unsupported,
    ] {
        answer_roundtrip(Answer::Deny { why });
    }
}

#[test]
fn documents_are_bovnar_with_the_entries_of_the_specification() {
    let bytes = encode_request(&Request::List {
        channel: 3,
        before: TS,
        after: Some(5),
        limit: 20,
        dir: Dir::Fwd,
    });
    assert_eq!(bovnar::json::detect(&bytes), bovnar::json::Format::Bovnar);
    let doc = DomDoc::parse(&bytes).expect("bovnar");
    let number = |key: &str| doc.get(key).and_then(DomNode::as_u64);
    assert_eq!(number("v"), Some(VERSION));
    assert_eq!(doc.get("t").and_then(DomNode::as_str), Some("list"));
    assert_eq!(number("c"), Some(3));
    assert_eq!(number("before"), Some(TS as u64));
    assert_eq!(number("after"), Some(5));
    assert_eq!(number("limit"), Some(20));
    assert_eq!(doc.get("dir").and_then(DomNode::as_str), Some("fwd"));

    let bytes = encode_request(&Request::Blob {
        channel: 1,
        hash: [0xab; 32],
        size: 10,
    });
    let doc = DomDoc::parse(&bytes).expect("bovnar");
    assert_eq!(
        doc.get("h").and_then(DomNode::as_str),
        Some("ab".repeat(32).as_str()),
        "the picture hash is hex text"
    );

    let bytes = encode_answer(
        &Answer::Refs {
            more: true,
            floor: None,
            refs: vec![reference(0), reference(1)],
        },
        true,
    );
    let doc = DomDoc::parse(&bytes).expect("bovnar");
    assert_eq!(doc.get("n").and_then(DomNode::as_u64), Some(2));
    assert_eq!(doc.get("last").and_then(DomNode::as_bool), Some(true));
    let first = doc.get("m").and_then(|m| m.at(0)).expect("a reference");
    assert_eq!(
        first.get("k").and_then(DomNode::as_bytes),
        Some(&reference(0).k[..]),
        "the reference key is a byte value"
    );
}

#[test]
fn unknown_entries_are_ignored() {
    let request = doc(|w| {
        head(w, "get", false)?;
        w.write_string("future", "x")?;
        w.write_uint("c", 2, 32, Base::DECIMAL)?;
        begin_list(w, "m")?;
        w.emit(Event::StructStart, EmitSpec::NONE)?;
        w.write_octets("k", &KEY)?;
        w.write_uint("ts", 5, 64, Base::DECIMAL)?;
        w.write_string("future", "y")?;
        w.emit(Event::StructEnd, EmitSpec::NONE)?;
        w.end_array_row()?;
        w.begin_struct("extra")?;
        w.write_bool("deep", true)?;
        w.end_struct()
    });
    assert_eq!(
        decode_request(&request),
        Ok(Request::Get {
            channel: 2,
            refs: vec![MessageRef { k: KEY, ts: 5 }],
        })
    );

    let answer = doc(|w| {
        head(w, "msgs", true)?;
        begin_list(w, "m")?;
        w.emit(Event::StructStart, EmitSpec::NONE)?;
        w.write_uint("ts", 5, 64, Base::DECIMAL)?;
        w.write_string("n", "Alice")?;
        w.write_string("b", "hi")?;
        w.write_uint("src", 1, 8, Base::DECIMAL)?;
        w.write_uint("future", 1, 8, Base::DECIMAL)?;
        w.begin_struct("e")?;
        w.write_uint("at", 9, 64, Base::DECIMAL)?;
        w.write_octets("k", &KEY)?;
        w.write_string("future", "z")?;
        w.end_struct()?;
        w.emit(Event::StructEnd, EmitSpec::NONE)?;
        w.end_array_row()?;
        w.write_uint("future", 1, 8, Base::DECIMAL)
    });
    assert_eq!(
        decode_answer(&answer),
        Ok(AnswerFrame {
            answer: Answer::Msgs {
                messages: vec![Message {
                    ts: 5,
                    second_hand: true,
                    edited: Some(Edited {
                        at: 9,
                        k: KEY,
                        rev: 1
                    }),
                    ..plain("hi")
                }],
            },
            last: true,
        }),
        "missing optional entries are absent, unknown ones are skipped"
    );
}

#[test]
fn requests_this_client_does_not_serve_are_unsupported() {
    for document in [r#".v = 1; .t = "later-addition";"#, r#".v = 1; .t = "";"#] {
        assert_eq!(
            decode_request(&text_doc(document)),
            Ok(Request::Unsupported),
            "{document}"
        );
    }
    let long_kind = format!(r#".v = 1; .t = "{}";"#, "x".repeat(200));
    assert_eq!(
        decode_request(&text_doc(&long_kind)),
        Ok(Request::Unsupported)
    );
}

#[test]
fn a_higher_version_is_refused_and_a_missing_one_is_malformed() {
    let newer = text_doc(r#".v = 2; .t = "list"; .c = 1; .before = 5;"#);
    assert_eq!(decode_request(&newer), Err(WireError::Version(2)));
    let newer = text_doc(r#".v = 7; .t = "deny"; .why = "busy";"#);
    assert_eq!(decode_answer(&newer), Err(WireError::Version(7)));

    for document in [
        r#".t = "list"; .c = 1; .before = 5;"#,
        r#".v = 0; .t = "list"; .c = 1; .before = 5;"#,
        r#".v = "1"; .t = "list"; .c = 1; .before = 5;"#,
        r#".v = 1; .c = 1; .before = 5;"#,
        r#".v = 1; .t = 4; .c = 1; .before = 5;"#,
    ] {
        assert_eq!(
            decode_request(&text_doc(document)),
            Err(WireError::Malformed),
            "{document}"
        );
    }
    for document in [
        r#".t = "deny"; .why = "busy";"#,
        r#".v = 1; .why = "busy";"#,
        r#".v = 1; .t = "hits"; .n = 0;"#,
    ] {
        assert_eq!(
            decode_answer(&text_doc(document)),
            Err(WireError::Malformed),
            "{document}"
        );
    }
}

#[test]
fn the_limit_of_a_list_is_bounded() {
    let limit = |document: &str| match decode_request(&text_doc(document)) {
        Ok(Request::List { limit, dir, .. }) => Ok((limit, dir)),
        Ok(other) => panic!("not a list: {other:?}"),
        Err(error) => Err(error),
    };
    assert_eq!(
        limit(r#".v = 1; .t = "list"; .c = 1; .before = 5;"#),
        Ok((500, Dir::Back)),
        "a missing limit is the largest one, a missing direction is back"
    );
    assert_eq!(
        limit(r#".v = 1; .t = "list"; .c = 1; .before = 5; .limit = 100000;"#),
        Ok((500, Dir::Back))
    );
    assert_eq!(
        limit(r#".v = 1; .t = "list"; .c = 1; .before = 5; .limit = 7; .dir = "fwd";"#),
        Ok((7, Dir::Fwd))
    );
    assert_eq!(
        limit(r#".v = 1; .t = "list"; .c = 1; .before = 5; .limit = 0;"#),
        Err(WireError::Malformed)
    );
}

#[test]
fn wrong_types_and_ranges_are_malformed() {
    for document in [
        // list
        r#".v = 1; .t = "list"; .before = 5;"#,
        r#".v = 1; .t = "list"; .c = 1;"#,
        r#".v = 1; .t = "list"; .c = "1"; .before = 5;"#,
        r#".v = 1; .t = "list"; .c = 4294967296; .before = 5;"#,
        r#".v = 1; .t = "list"; .c = 1; .before = -5;"#,
        r#".v = 1; .t = "list"; .c = 1; .before = 9223372036854775808;"#,
        r#".v = 1; .t = "list"; .c = 1; .before = 5.5;"#,
        r#".v = 1; .t = "list"; .c = 1; .before = 5; .after = "1";"#,
        r#".v = 1; .t = "list"; .c = 1; .before = 5; .limit = "9";"#,
        r#".v = 1; .t = "list"; .c = 1; .before = 5; .dir = "sideways";"#,
        r#".v = 1; .t = "list"; .c = 1; .before = 5; .dir = 1;"#,
        // get
        r#".v = 1; .t = "get"; .c = 1;"#,
        r#".v = 1; .t = "get"; .c = 1; .m = 5;"#,
        r#".v = 1; .t = "get"; .c = 1; .m = [5];"#,
        r#".v = 1; .t = "get"; .c = 1; .m = [{.ts = 5;}];"#,
        r#".v = 1; .t = "get"; .c = 1; .m = [{.k = "0123456789abcdef"; .ts = 5;}];"#,
        // blob
        r#".v = 1; .t = "blob"; .c = 1; .h = "abcd"; .n = 5;"#,
        r#".v = 1; .t = "blob"; .c = 1; .h = "ABABABABABABABABABABABABABABABABABABABABABABABABABABABABABABABAB"; .n = 5;"#,
        r#".v = 1; .t = "blob"; .c = 1; .h = "zzababababababababababababababababababababababababababababababab"; .n = 5;"#,
        r#".v = 1; .t = "blob"; .c = 1; .h = "abababababababababababababababababababababababababababababababab"; .n = 0;"#,
        r#".v = 1; .t = "blob"; .c = 1; .h = "abababababababababababababababababababababababababababababababab";"#,
        // proof
        r#".v = 1; .t = "proof";"#,
        r#".v = 1; .t = "proof"; .macs = ["ab"];"#,
        // not a document at all
        r#"{"v":1,"t":"list","c":1,"before":5}"#,
        r#".v = 1; .t = "list"; .c = 1; .before = 5"#,
        "",
    ] {
        assert_eq!(
            decode_request(&text_doc(document)),
            Err(WireError::Malformed),
            "{document}"
        );
    }
    for document in [
        r#".v = 1; .t = "refs"; .n = 0; .m = [];"#,
        r#".v = 1; .t = "refs"; .n = 0; .more = 1; .m = [];"#,
        r#".v = 1; .t = "refs"; .more = false; .m = [];"#,
        r#".v = 1; .t = "refs"; .n = 0; .more = false;"#,
        r#".v = 1; .t = "refs"; .n = 0; .more = false; .floor = "x"; .m = [];"#,
        r#".v = 1; .t = "refs"; .n = 0; .more = false; .m = []; .last = 1;"#,
        r#".v = 1; .t = "msgs";"#,
        r#".v = 1; .t = "msgs"; .m = [{.ts = 5; .n = "a"; .src = 0;}];"#,
        r#".v = 1; .t = "msgs"; .m = [{.ts = 5; .n = "a"; .b = "x";}];"#,
        r#".v = 1; .t = "msgs"; .m = [{.ts = 5; .n = "a"; .b = "x"; .src = 2;}];"#,
        r#".v = 1; .t = "msgs"; .m = [{.ts = -5; .n = "a"; .b = "x"; .src = 0;}];"#,
        r#".v = 1; .t = "msgs"; .m = [{.ts = 5; .n = 1; .b = "x"; .src = 0;}];"#,
        r#".v = 1; .t = "msgs"; .m = [{.ts = 5; .n = "a"; .h = "xyz"; .b = "x"; .src = 0;}];"#,
        r#".v = 1; .t = "msgs"; .m = [{.ts = 5; .n = "a"; .h = ""; .b = "x"; .src = 0;}];"#,
        r#".v = 1; .t = "msgs"; .m = [{.ts = 5; .n = "a"; .b = "x"; .k = "abc"; .src = 0;}];"#,
        r#".v = 1; .t = "msgs"; .m = [{.ts = 5; .n = "a"; .b = "x"; .src = 0; .e = 4;}];"#,
        r#".v = 1; .t = "msgs"; .m = [{.ts = 5; .n = "a"; .b = "x"; .src = 0; .e = {.at = 4;};}];"#,
        r#".v = 1; .t = "blob";"#,
        r#".v = 1; .t = "blob"; .d = "text";"#,
        r#".v = 1; .t = "chal";"#,
        r#".v = 1; .t = "chal"; .nonce = "0123456789abcdef";"#,
        r#".v = 1; .t = "deny";"#,
        r#".v = 1; .t = "deny"; .why = 3;"#,
    ] {
        assert_eq!(
            decode_answer(&text_doc(document)),
            Err(WireError::Malformed),
            "{document}"
        );
    }
}

#[test]
fn byte_values_of_the_wrong_length_are_malformed() {
    for len in [0, 15, 17, 32] {
        let key = vec![1; len];
        let get = doc(|w| {
            head(w, "get", false)?;
            w.write_uint("c", 1, 32, Base::DECIMAL)?;
            begin_list(w, "m")?;
            w.emit(Event::StructStart, EmitSpec::NONE)?;
            w.write_octets("k", &key)?;
            w.write_uint("ts", 5, 64, Base::DECIMAL)?;
            w.emit(Event::StructEnd, EmitSpec::NONE)?;
            w.end_array_row()
        });
        assert_eq!(decode_request(&get), Err(WireError::Malformed), "{len}");

        let chal = doc(|w| {
            head(w, "chal", true)?;
            w.write_octets("nonce", &key)
        });
        assert_eq!(decode_answer(&chal), Err(WireError::Malformed), "{len}");

        let edited = doc(|w| {
            head(w, "msgs", true)?;
            begin_list(w, "m")?;
            w.emit(Event::StructStart, EmitSpec::NONE)?;
            w.write_uint("ts", 5, 64, Base::DECIMAL)?;
            w.write_string("n", "a")?;
            w.write_string("b", "x")?;
            w.write_uint("src", 0, 8, Base::DECIMAL)?;
            w.begin_struct("e")?;
            w.write_uint("at", 9, 64, Base::DECIMAL)?;
            w.write_octets("k", &key)?;
            w.end_struct()?;
            w.emit(Event::StructEnd, EmitSpec::NONE)?;
            w.end_array_row()
        });
        assert_eq!(decode_answer(&edited), Err(WireError::Malformed), "{len}");
    }
    let proof = doc(|w| {
        head(w, "proof", false)?;
        begin_list(w, "macs")?;
        write_octets_item(w, &[1; 31])?;
        w.end_array_row()
    });
    assert_eq!(decode_request(&proof), Err(WireError::Malformed));
    let empty_blob = doc(|w| {
        head(w, "blob", true)?;
        w.write_octets("d", &[])
    });
    assert_eq!(decode_answer(&empty_blob), Err(WireError::Malformed));
}

#[test]
fn text_over_its_limit_is_malformed() {
    let msgs = |message: Message| {
        encode_answer(
            &Answer::Msgs {
                messages: vec![message],
            },
            true,
        )
    };
    let at_the_limit = Message {
        n: "n".repeat(MAX_NAME),
        h: Some("a".repeat(MAX_CERT_HASH)),
        ..plain(&"b".repeat(MAX_BODY))
    };
    assert!(decode_answer(&msgs(at_the_limit)).is_ok());
    for message in [
        plain(&"b".repeat(MAX_BODY + 1)),
        Message {
            n: "n".repeat(MAX_NAME + 1),
            ..plain("x")
        },
        Message {
            h: Some("a".repeat(MAX_CERT_HASH + 1)),
            ..plain("x")
        },
    ] {
        assert_eq!(decode_answer(&msgs(message)), Err(WireError::Malformed));
    }
}

#[test]
fn a_count_that_does_not_match_the_references_is_malformed() {
    let refs = doc(|w| {
        head(w, "refs", true)?;
        w.write_uint("n", 3, 32, Base::DECIMAL)?;
        w.write_bool("more", false)?;
        write_refs(w, &[reference(0), reference(1)])
    });
    assert_eq!(decode_answer(&refs), Err(WireError::Malformed));
}

#[test]
fn too_many_items_are_too_large() {
    let refs: Vec<_> = (0..=MAX_LIST).map(reference).collect();
    let get = doc(|w| {
        head(w, "get", false)?;
        w.write_uint("c", 1, 32, Base::DECIMAL)?;
        write_refs(w, &refs)
    });
    assert_eq!(decode_request(&get), Err(WireError::TooLarge));
    let answer = encode_answer(
        &Answer::Refs {
            more: false,
            floor: None,
            refs: refs.clone(),
        },
        true,
    );
    assert_eq!(decode_answer(&answer), Err(WireError::TooLarge));
    assert_eq!(
        decode_request(&encode_request(&Request::Get { channel: 1, refs })).map(|request| {
            match request {
                Request::Get { refs, .. } => refs.len(),
                _ => 0,
            }
        }),
        Ok(MAX_LIST),
        "the encoder does not send more than the holder accepts"
    );

    let proof = doc(|w| {
        head(w, "proof", false)?;
        begin_list(w, "macs")?;
        for _ in 0..=MAX_PROOFS {
            write_octets_item(w, &[1; 32])?;
        }
        w.end_array_row()
    });
    assert_eq!(decode_request(&proof), Err(WireError::TooLarge));

    let messages = vec![plain("x"); MAX_LIST + 1];
    let msgs = encode_answer(&Answer::Msgs { messages }, true);
    assert_eq!(decode_answer(&msgs), Err(WireError::TooLarge));

    let big_picture = text_doc(
        r#".v = 1; .t = "blob"; .c = 1; .h = "abababababababababababababababababababababababababababababababab"; .n = 524289;"#,
    );
    assert_eq!(decode_request(&big_picture), Err(WireError::TooLarge));
    let blob = doc(|w| {
        head(w, "blob", true)?;
        w.write_octets("d", &vec![0; MAX_BLOB + 1])
    });
    assert_eq!(decode_answer(&blob), Err(WireError::TooLarge));
}

#[test]
fn an_oversize_document_is_refused_before_it_is_decoded() {
    // Valid up to the limit, so only the size check can refuse it.
    let base = r#".v = 1; .t = "deny"; .why = "busy";"#;
    let mut document = text_doc(base);
    while document.len() < MAX_FRAME {
        let room = MAX_FRAME - document.len();
        let index = document.len();
        let entry = format!(r#".p{index} = "{}";"#, "a".repeat(room.min(60_000)));
        if entry.len() > room {
            document.resize(MAX_FRAME, b' ');
        } else {
            document.extend_from_slice(entry.as_bytes());
        }
    }
    assert_eq!(document.len(), MAX_FRAME);
    assert!(decode_answer(&document).is_ok(), "the limit itself is fine");
    document.push(b' ');
    assert_eq!(decode_answer(&document), Err(WireError::TooLarge));
    assert_eq!(decode_request(&document), Err(WireError::TooLarge));
    // Garbage of that size is refused for its size, not parsed.
    assert_eq!(
        decode_request(&vec![b'{'; MAX_FRAME + 1]),
        Err(WireError::TooLarge)
    );
}

#[test]
fn a_deeply_nested_document_is_refused() {
    let nested_lists = |depth: usize| {
        text_doc(&format!(
            r#".v = 1; .t = "deny"; .why = "busy"; .x = {}1{};"#,
            "[".repeat(depth),
            "]".repeat(depth)
        ))
    };
    let nested_sets = |depth: usize| {
        text_doc(&format!(
            r#".v = 1; .t = "deny"; .why = "busy"; {}.y = 1;{}"#,
            ".x = {".repeat(depth),
            "};".repeat(depth)
        ))
    };
    let depth = usize::from(MAX_DEPTH);
    assert!(decode_answer(&nested_lists(depth)).is_ok());
    assert!(decode_answer(&nested_sets(depth)).is_ok());
    for document in [
        nested_lists(depth + 1),
        nested_sets(depth + 1),
        nested_sets(200),
    ] {
        assert_eq!(decode_answer(&document), Err(WireError::Malformed));
        assert_eq!(decode_request(&document), Err(WireError::Malformed));
    }
}

#[test]
fn an_unknown_deny_reason_reads_as_unsupported() {
    let deny = text_doc(r#".v = 1; .t = "deny"; .why = "moon-phase"; .last = true;"#);
    assert_eq!(
        decode_answer(&deny),
        Ok(AnswerFrame {
            answer: Answer::Deny {
                why: DenyReason::Unsupported
            },
            last: true,
        })
    );
}

#[test]
fn an_answer_that_does_not_fit_a_frame_becomes_a_deny() {
    let messages = vec![plain(&"b".repeat(MAX_BODY)); 200];
    let bytes = encode_answer(&Answer::Msgs { messages }, true);
    assert_eq!(
        decode_answer(&bytes),
        Ok(AnswerFrame {
            answer: Answer::Deny {
                why: DenyReason::TooLarge
            },
            last: true,
        })
    );
}

fn decode_frames(frames: &[Vec<u8>]) -> Vec<Message> {
    let mut all = Vec::new();
    for (index, frame) in frames.iter().enumerate() {
        assert!(frame.len() <= MAX_FRAME, "{} bytes", frame.len());
        let decoded = decode_answer(frame).expect("a valid frame");
        assert_eq!(
            decoded.last,
            index == frames.len() - 1,
            "only the last frame is marked"
        );
        match decoded.answer {
            Answer::Msgs { messages } => all.extend(messages),
            other => panic!("not messages: {other:?}"),
        }
    }
    all
}

#[test]
fn many_messages_are_split_into_frames() {
    let messages: Vec<_> = (0..MAX_LIST)
        .map(|index| Message {
            ts: TS + index as i64,
            edited: (index % 3 == 0).then_some(Edited {
                at: TS,
                k: KEY,
                rev: 1,
            }),
            h: index.is_multiple_of(2).then(|| "ab".repeat(20)),
            ..plain(&"b".repeat(MAX_BODY))
        })
        .collect();
    let frames = encode_messages(&messages);
    assert!(frames.len() > 1, "{} frames", frames.len());
    assert!(frames.iter().map(Vec::len).sum::<usize>() <= MAX_ANSWER);
    assert_eq!(decode_frames(&frames), messages);
}

#[test]
fn no_messages_are_one_last_frame() {
    let frames = encode_messages(&[]);
    assert_eq!(frames.len(), 1);
    assert_eq!(decode_frames(&frames), Vec::new());
}

#[test]
fn messages_beyond_the_answer_limit_are_not_sent() {
    // Twice the limit in bodies alone.
    let count = 2 * MAX_ANSWER / MAX_BODY;
    let messages: Vec<_> = (0..count)
        .map(|index| Message {
            ts: TS + index as i64,
            ..plain(&"b".repeat(MAX_BODY))
        })
        .collect();
    let frames = encode_messages(&messages);
    let total: usize = frames.iter().map(Vec::len).sum();
    assert!(total <= MAX_ANSWER, "{total} bytes");
    assert!(
        total > MAX_ANSWER - 2 * RECORD_RESERVE,
        "the answer is filled up: {total} bytes"
    );
    let sent = decode_frames(&frames);
    assert!(!sent.is_empty() && sent.len() < count);
    assert_eq!(sent, messages[..sent.len()], "the first ones, in order");
}

#[test]
fn a_record_never_outgrows_the_room_kept_for_it() {
    // The bytes Bovnar writes with an escape, and a body made of nothing else.
    for worst in ['"', '\\', '\n', '\t', '\r', '\u{b}', '\u{c}'] {
        let message = Message {
            n: worst.to_string().repeat(MAX_NAME),
            h: Some("a".repeat(MAX_CERT_HASH)),
            b: worst.to_string().repeat(MAX_BODY),
            k: Some("0123456789abcdef".into()),
            second_hand: true,
            edited: Some(Edited {
                at: i64::MAX,
                k: KEY,
                rev: u32::MAX,
            }),
            ts: i64::MAX,
        };
        let frame = encode_answer(
            &Answer::Msgs {
                messages: vec![message.clone()],
            },
            true,
        );
        assert!(
            frame.len() <= RECORD_RESERVE,
            "{worst:?}: {} bytes",
            frame.len()
        );
        assert_eq!(
            decode_frames(&encode_messages(&vec![message.clone(); 150])),
            vec![message; 150],
            "{worst:?}"
        );
    }
}

#[test]
fn messages_the_requester_would_refuse_are_left_out() {
    let messages = vec![
        plain("first"),
        plain(&"b".repeat(MAX_BODY + 1)),
        Message {
            h: Some("not hex".into()),
            ..plain("x")
        },
        Message {
            k: Some("abc".into()),
            ..plain("x")
        },
        plain("last"),
    ];
    assert_eq!(
        decode_frames(&encode_messages(&messages)),
        vec![plain("first"), plain("last")]
    );
}

#[test]
fn control_characters_bovnar_cannot_carry_become_underscores() {
    let message = Message {
        n: "A\u{1}lice".into(),
        ..plain("one\u{0}two\u{1f}three\u{7f}\nfour")
    };
    assert_eq!(
        decode_frames(&encode_messages(&[message])),
        vec![Message {
            n: "A_lice".into(),
            ..plain("one_two_three_\nfour")
        }]
    );
}

#[test]
fn negative_times_are_written_as_zero() {
    let bytes = encode_request(&Request::List {
        channel: 1,
        before: -5,
        after: Some(i64::MIN),
        limit: 10,
        dir: Dir::Back,
    });
    assert_eq!(
        decode_request(&bytes),
        Ok(Request::List {
            channel: 1,
            before: 0,
            after: Some(0),
            limit: 10,
            dir: Dir::Back,
        })
    );
}

#[test]
fn frames_carry_their_length() {
    let document = encode_answer(
        &Answer::Deny {
            why: DenyReason::Busy,
        },
        true,
    );
    let framed = frame(&document);
    let (header, body) = framed.split_at(4);
    assert_eq!(body, document);
    let header: [u8; 4] = header.try_into().expect("four bytes");
    assert_eq!(frame_len(header), Ok(document.len()));

    assert_eq!(frame_len([0, 0, 0, 0]), Err(WireError::TooLarge));
    assert_eq!(frame_len([0, 0, 0, 1]), Ok(1));
    assert_eq!(frame_len((MAX_FRAME as u32).to_be_bytes()), Ok(MAX_FRAME));
    assert_eq!(
        frame_len((MAX_FRAME as u32 + 1).to_be_bytes()),
        Err(WireError::TooLarge)
    );
    assert_eq!(frame_len([0xff; 4]), Err(WireError::TooLarge));
}

fn hit(index: usize, excerpt: &str) -> Hit {
    Hit {
        m: reference(index),
        n: "Alice".into(),
        h: index.is_multiple_of(2).then(|| "ab".repeat(20)),
        s: excerpt.into(),
    }
}

#[test]
fn a_search_and_its_hits_survive_the_round_trip() {
    request_roundtrip(Request::Search {
        channel: 4,
        query: "über pizza 東京".into(),
        before: Some(TS),
        limit: 20,
    });
    request_roundtrip(Request::Search {
        channel: 4,
        query: "pizza".into(),
        before: None,
        limit: MAX_HITS as u32,
    });
    answer_roundtrip(Answer::Hits {
        more: true,
        hits: (0..MAX_HITS)
            .map(|i| hit(i, "… a \"pizza\" <b>night</b> …"))
            .collect(),
    });
    answer_roundtrip(Answer::Hits {
        more: false,
        hits: Vec::new(),
    });
}

#[test]
fn a_search_limit_is_cut_and_a_query_is_checked() {
    let search = |query: &str, limit: u64| {
        doc(|w| {
            w.write_uint("v", 1, 8, Base::DECIMAL)?;
            w.write_string("t", "search")?;
            w.write_uint("c", 1, 32, Base::DECIMAL)?;
            w.write_string("q", query)?;
            w.write_uint("limit", limit, 32, Base::DECIMAL)
        })
    };
    assert!(matches!(
        decode_request(&search("pizza", 999)),
        Ok(Request::Search { limit: 50, .. })
    ));
    assert_eq!(
        decode_request(&search("pizza", 0)),
        Err(WireError::Malformed)
    );
    assert_eq!(decode_request(&search("  ", 5)), Err(WireError::Malformed));
    assert_eq!(
        decode_request(&search(&"x".repeat(MAX_QUERY + 1), 5)),
        Err(WireError::Malformed)
    );
}

#[test]
fn hits_over_their_limits_are_refused() {
    let long = Answer::Hits {
        more: false,
        hits: vec![hit(1, &"s".repeat(MAX_EXCERPT + 1))],
    };
    assert_eq!(
        decode_answer(&encode_answer(&long, true)),
        Err(WireError::Malformed)
    );
    let many = Answer::Hits {
        more: false,
        hits: (0..=MAX_HITS).map(|i| hit(i, "x")).collect(),
    };
    assert_eq!(
        decode_answer(&encode_answer(&many, true)),
        Err(WireError::TooLarge)
    );
    let bad_cert = Answer::Hits {
        more: false,
        hits: vec![Hit {
            h: Some("not hex".into()),
            ..hit(1, "x")
        }],
    };
    assert_eq!(
        decode_answer(&encode_answer(&bad_cert, true)),
        Err(WireError::Malformed)
    );
}

fn record(q: u64, what: ChangeWhat) -> ChangeRecord {
    ChangeRecord {
        q,
        what,
        m: reference(q as usize),
        at: TS + 100,
        by: "ab".repeat(20),
        rev: 2,
        qk: vec![[4; 16], [5; 16]],
    }
}

#[test]
fn a_changes_request_and_its_records_survive_the_round_trip() {
    request_roundtrip(Request::Changes {
        channel: 3,
        since: Some((u64::MAX >> 1, 17)),
        limit: 100,
    });
    request_roundtrip(Request::Changes {
        channel: 3,
        since: None,
        limit: MAX_CHANGES as u32,
    });
    answer_roundtrip(Answer::Changes {
        epoch: 99,
        next: 4,
        more: true,
        reset: false,
        records: vec![
            record(1, ChangeWhat::Delete),
            record(
                2,
                ChangeWhat::Edit {
                    body: Some("<b>new</b> text".into()),
                },
            ),
            ChangeRecord {
                qk: Vec::new(),
                ..record(3, ChangeWhat::Edit { body: None })
            },
        ],
    });
    answer_roundtrip(Answer::Changes {
        epoch: 1,
        next: 1,
        more: false,
        reset: true,
        records: Vec::new(),
    });
}

#[test]
fn change_records_are_validated() {
    let bad = |record: ChangeRecord| {
        let answer = Answer::Changes {
            epoch: 1,
            next: 2,
            more: false,
            reset: false,
            records: vec![record],
        };
        decode_answer(&encode_answer(&answer, true))
    };
    assert_eq!(
        bad(ChangeRecord {
            by: "not hex".into(),
            ..record(1, ChangeWhat::Delete)
        }),
        Err(WireError::Malformed)
    );
    assert_eq!(
        bad(ChangeRecord {
            rev: 0,
            ..record(1, ChangeWhat::Delete)
        }),
        Err(WireError::Malformed)
    );
    let many = Answer::Changes {
        epoch: 1,
        next: 2,
        more: false,
        reset: false,
        records: (0..=MAX_CHANGES as u64)
            .map(|q| record(q, ChangeWhat::Delete))
            .collect(),
    };
    assert!(decode_answer(&encode_answer(&many, true)).is_err());
}

#[test]
fn an_edit_mark_without_a_revision_reads_as_the_first() {
    let doc = doc(|w| {
        w.write_uint("v", 1, 8, Base::DECIMAL)?;
        w.write_string("t", "msgs")?;
        w.write_bool("last", true)?;
        begin_list(w, "m")?;
        w.emit(Event::StructStart, EmitSpec::NONE)?;
        w.write_uint("ts", 5, 64, Base::DECIMAL)?;
        w.write_string("n", "A")?;
        w.write_null("h")?;
        w.write_string("b", "x")?;
        w.write_null("k")?;
        w.write_uint("src", 0, 8, Base::DECIMAL)?;
        w.begin_struct("e")?;
        w.write_uint("at", 6, 64, Base::DECIMAL)?;
        w.write_octets("k", &KEY)?;
        w.end_struct()?;
        w.emit(Event::StructEnd, EmitSpec::NONE)?;
        w.end_array_row()
    });
    let Ok(AnswerFrame {
        answer: Answer::Msgs { messages },
        ..
    }) = decode_answer(&doc)
    else {
        panic!("one message expected");
    };
    assert_eq!(messages[0].edited.map(|e| e.rev), Some(1));
}

/// The documents and keys Mumcord's own code wrote (`v2_fixtures.txt`), by name.
fn fixture(name: &str) -> Vec<u8> {
    let line = include_str!("v2_fixtures.txt")
        .lines()
        .filter(|line| !line.starts_with('#'))
        .find_map(|line| line.strip_prefix(name)?.strip_prefix(' '))
        .unwrap_or_else(|| panic!("no fixture {name}"));
    (0..line.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&line[i..i + 2], 16).expect("hex fixture"))
        .collect()
}

const FIXTURE_PICTURE: &str = "<img data-mumcord-image=\"abababababababababababababababababababababababababababababababab:68:png:1x1\">";

#[test]
fn requests_match_mumcords_encoder_byte_for_byte() {
    let refs = vec![
        MessageRef { k: KEY, ts: TS },
        MessageRef {
            k: {
                let mut k = KEY;
                k[0] = 1;
                k
            },
            ts: TS + 1,
        },
    ];
    for (name, request) in [
        (
            "req_list",
            Request::List {
                channel: 3,
                before: TS,
                after: Some(TS - 86_400_000),
                limit: 500,
                dir: Dir::Back,
            },
        ),
        (
            "req_list_fwd",
            Request::List {
                channel: 0,
                before: TS,
                after: None,
                limit: 20,
                dir: Dir::Fwd,
            },
        ),
        ("req_get", Request::Get { channel: 3, refs }),
        (
            "req_blob",
            Request::Blob {
                channel: 3,
                hash: [0xab; 32],
                size: 68,
            },
        ),
        (
            "req_proof",
            Request::Proof {
                macs: vec![[1; 32], [2; 32]],
            },
        ),
    ] {
        let bytes = fixture(name);
        assert_eq!(encode_request(&request), bytes, "{name}");
        assert_eq!(decode_request(&bytes), Ok(request), "{name}");
    }
}

#[test]
fn answers_match_mumcords_encoder_byte_for_byte() {
    let mut k2 = KEY;
    k2[0] = 1;
    let refs = vec![
        MessageRef { k: KEY, ts: TS },
        MessageRef { k: k2, ts: TS + 1 },
    ];
    let mut answers = vec![
        (
            "ans_refs_floor".to_owned(),
            Answer::Refs {
                more: true,
                floor: Some(TS - 1000),
                refs,
            },
            true,
        ),
        (
            "ans_refs".to_owned(),
            Answer::Refs {
                more: false,
                floor: None,
                refs: Vec::new(),
            },
            true,
        ),
        (
            "ans_blob".to_owned(),
            Answer::Blob {
                bytes: vec![1, 2, 3, 250],
            },
            true,
        ),
        (
            "ans_chal".to_owned(),
            Answer::Chal { nonce: [9; 16] },
            false,
        ),
    ];
    for (name, why) in [
        ("not_allowed", DenyReason::NotAllowed),
        ("locked", DenyReason::Locked),
        ("rate", DenyReason::Rate),
        ("busy", DenyReason::Busy),
        ("too_large", DenyReason::TooLarge),
        ("use_v1", DenyReason::UseV1),
        ("unsupported", DenyReason::Unsupported),
    ] {
        answers.push((format!("ans_deny_{name}"), Answer::Deny { why }, true));
    }
    for (name, answer, last) in answers {
        let bytes = fixture(&name);
        assert_eq!(encode_answer(&answer, last), bytes, "{name}");
        assert_eq!(
            decode_answer(&bytes),
            Ok(AnswerFrame { answer, last }),
            "{name}"
        );
    }
}

#[test]
fn message_records_match_mumcords_encoder_byte_for_byte() {
    let messages = vec![
        plain("<p>hi</p>"),
        Message {
            b: format!("<p>line one\nline\ttwo</p> \"quoted\" \\ ünï {FIXTURE_PICTURE}"),
            edited: None,
            ..full()
        },
    ];
    let frames = encode_messages(&messages);
    assert_eq!(frames, vec![fixture("ans_msgs")]);
    assert_eq!(
        decode_answer(&frames[0]),
        Ok(AnswerFrame {
            answer: Answer::Msgs { messages },
            last: true
        })
    );
    assert_eq!(encode_messages(&[]), vec![fixture("ans_msgs_empty")]);
}

#[test]
fn reference_keys_match_mumcords_ref_key() {
    use super::super::hash::{Content, ref_key};
    let picture = format!("<p>look {FIXTURE_PICTURE}</p>");
    for (name, channel, sender, cert, body) in [
        (
            "ref_cert",
            "Lobby",
            "Alice",
            Some("aa"),
            "<p>Hello   <b>world</b> &amp; you</p>",
        ),
        ("ref_name", "Lobby", "Alice", None, "hi"),
        (
            "ref_sub",
            "Raid/Team",
            "Bob",
            Some("0123456789abcdef0123456789abcdef01234567"),
            "x",
        ),
        (
            "ref_picture",
            "Lobby",
            "Alice",
            Some("aa"),
            picture.as_str(),
        ),
    ] {
        let content = Content {
            channel,
            sender_name: sender,
            sender_cert_hash: cert,
            sent_at: TS,
            body,
        };
        assert_eq!(ref_key(&content).to_vec(), fixture(name), "{name}");
    }
}

fn fixture_hit(k: RefKey, ts: i64, n: &str, h: Option<String>, s: &str) -> Hit {
    Hit {
        m: MessageRef { k, ts },
        n: n.into(),
        h,
        s: s.into(),
    }
}

fn second_key() -> RefKey {
    let mut k = KEY;
    k[0] = 1;
    k
}

#[test]
fn search_and_changes_requests_match_mumcords_encoder_byte_for_byte() {
    for (name, request) in [
        (
            "req_search",
            Request::Search {
                channel: 3,
                query: "hello wörld \"a\" OR b*".into(),
                before: Some(TS),
                limit: 50,
            },
        ),
        (
            "req_search_plain",
            Request::Search {
                channel: 0,
                query: "hello".into(),
                before: None,
                limit: 20,
            },
        ),
        (
            "req_changes",
            Request::Changes {
                channel: 3,
                since: Some((0x0123_4567_89ab_cdef, 7)),
                limit: 1000,
            },
        ),
        (
            "req_changes_start",
            Request::Changes {
                channel: 3,
                since: None,
                limit: 100,
            },
        ),
    ] {
        let bytes = fixture(name);
        assert_eq!(encode_request(&request), bytes, "{name}");
        assert_eq!(decode_request(&bytes), Ok(request), "{name}");
    }
}

#[test]
fn hits_changes_and_edited_messages_match_mumcords_encoder_byte_for_byte() {
    let hits = Answer::Hits {
        more: true,
        hits: vec![
            fixture_hit(
                KEY,
                TS,
                "Alice",
                Some("ab".repeat(20)),
                "…say \"hello\" \\ wörld…",
            ),
            fixture_hit(second_key(), TS - 1, "Bob", None, "hello"),
        ],
    };
    let changes = Answer::Changes {
        epoch: 0x0123_4567_89ab_cdef,
        next: 9,
        more: false,
        reset: true,
        records: vec![
            ChangeRecord {
                q: 4,
                what: ChangeWhat::Edit {
                    body: Some("<p>new \"text\"</p>".into()),
                },
                m: MessageRef { k: KEY, ts: TS },
                at: TS + 60_000,
                by: "ab".repeat(20),
                rev: 2,
                qk: vec![[1; 16], [2; 16]],
            },
            ChangeRecord {
                q: 6,
                what: ChangeWhat::Edit { body: None },
                m: MessageRef {
                    k: second_key(),
                    ts: TS - 86_400_000,
                },
                at: TS + 1,
                by: "cd".repeat(20),
                rev: 1,
                qk: Vec::new(),
            },
            ChangeRecord {
                q: 8,
                what: ChangeWhat::Delete,
                m: MessageRef { k: KEY, ts: TS + 5 },
                at: TS + 120_000,
                by: "ab".repeat(20),
                rev: 1,
                qk: vec![[3; 16]],
            },
        ],
    };
    for (name, answer) in [
        ("ans_hits", hits),
        (
            "ans_hits_empty",
            Answer::Hits {
                more: false,
                hits: Vec::new(),
            },
        ),
        ("ans_changes", changes),
        (
            "ans_changes_empty",
            Answer::Changes {
                epoch: 5,
                next: 1,
                more: false,
                reset: false,
                records: Vec::new(),
            },
        ),
    ] {
        let bytes = fixture(name);
        assert_eq!(encode_answer(&answer, true), bytes, "{name}");
        assert_eq!(
            decode_answer(&bytes),
            Ok(AnswerFrame { answer, last: true }),
            "{name}"
        );
    }
    let edited = Message {
        ts: TS,
        n: "Alice".into(),
        h: Some("ab".repeat(20)),
        b: "<p>edited</p>".into(),
        k: None,
        second_hand: false,
        edited: Some(Edited {
            at: TS + 60_000,
            k: KEY,
            rev: 3,
        }),
    };
    assert_eq!(
        encode_messages(std::slice::from_ref(&edited)),
        vec![fixture("ans_msgs_edited_0")]
    );
}

#[test]
fn slow_carrier_slices_match_mumcords_encoder_byte_for_byte() {
    use crate::history::core::DATA_ID2;
    use crate::history::slices::{Assembled, Slicing};
    assert_eq!(DATA_ID2, "mumcord.history2");
    let slow = Slicing {
        version: 2,
        max_document: 64 * 1024,
    };
    let many = Answer::Hits {
        more: false,
        hits: (0..20)
            .map(|i| fixture_hit(KEY, TS - i, &format!("Person {i}"), None, &"x".repeat(150)))
            .collect(),
    };
    let packets = slow.packets(5, &encode_answer(&many, true));
    assert!(packets.len() > 1);
    let mut assembler = slow.assembler();
    for (i, packet) in packets.iter().enumerate() {
        assert_eq!(packet, &fixture(&format!("slow_hits_{i}")), "slice {i}");
        let slice = slow.decode_packet(packet).expect("slice");
        if let Assembled::Document(document) = assembler.push(1, slice) {
            assert_eq!(decode_answer(&document).map(|f| f.answer), Ok(many.clone()));
        }
    }
    let request = Request::Search {
        channel: 3,
        query: "hello".into(),
        before: None,
        limit: 20,
    };
    assert_eq!(
        slow.packets(9, &encode_request(&request)),
        vec![fixture("slow_req_search_0")]
    );
}

#[test]
fn change_notices_match_mumcords_encoder_byte_for_byte() {
    use crate::history::msgedit::{self, Change, Notice};
    let edit = Notice {
        change: Change::Edit {
            body: "<b>new</b> text".into(),
        },
        channel: Some("Lobby/Team 1".into()),
        message: MessageRef { k: KEY, ts: TS },
        now: TS + 93_000,
        at: TS + 92_000,
        rev: 3,
        quote_keys: vec![[1; 16], [2; 16]],
    };
    let del = Notice {
        change: Change::Delete,
        channel: Some("Lobby".into()),
        message: MessageRef { k: KEY, ts: TS },
        now: TS + 93_000,
        at: TS + 93_000,
        rev: 1,
        quote_keys: Vec::new(),
    };
    for (name, notice) in [("notice_edit", edit), ("notice_del", del)] {
        let document = fixture(name);
        assert_eq!(msgedit::encode(&notice).as_ref(), Some(&document), "{name}");
        assert_eq!(msgedit::decode(&document), Ok(notice), "{name}");
        assert_eq!(
            msgedit::packets(5, &document),
            vec![fixture(&format!("{name}_packet_0"))]
        );
    }
}
