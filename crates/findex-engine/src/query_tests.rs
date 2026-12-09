//! Parser tests; end-to-end Query tests over a Catalog live in `tests.rs`.

use super::*;

fn p(q: &str) -> Result<Parsed, QueryError> {
    parse(q, 0)
}

#[test]
fn lexes_operators_groups_quotes_and_entities() {
    assert_eq!(
        lex(r#"a "b c"|!d <e f> x&vert:y &#65:"#),
        vec![
            Tok::Word("a".into()),
            Tok::Word("b c".into()),
            Tok::Or,
            Tok::Not,
            Tok::Word("d".into()),
            Tok::Open,
            Tok::Word("e".into()),
            Tok::Word("f".into()),
            Tok::Close,
            Tok::Word("x|y".into()),
            Tok::Word("A".into()),
        ]
    );
}

#[test]
fn comparisons_are_not_groups() {
    assert_eq!(
        lex("size:<1mb dm:>2022"),
        vec![Tok::Word("size:<1mb".into()), Tok::Word("dm:>2022".into())]
    );
}

#[test]
fn filter_groups_apply_the_filter_to_each_term() {
    assert_eq!(
        lex("ext:<jpg | png>"),
        vec![
            Tok::Open,
            Tok::Word("ext:jpg".into()),
            Tok::Or,
            Tok::Word("ext:png".into()),
            Tok::Close
        ]
    );
}

#[test]
fn or_binds_tighter_than_and() -> Result<(), QueryError> {
    let parsed = p("a b|c")?;
    let Node::And(parts) = parsed.root else {
        panic!("expected AND");
    };
    assert!(matches!(parts.as_slice(), [Node::Term(_), Node::Or(o)] if o.len() == 2));
    Ok(())
}

#[test]
fn modifiers_filters_and_errors() -> Result<(), QueryError> {
    let Node::Term(t) = p("case:path:Foo")?.root else {
        panic!("expected a term");
    };
    assert!(t.mods.case && t.mods.path);
    assert!(matches!(t.test, Test::Text(Target::FullPath, Pattern::Sub(ref s)) if s == "Foo"));
    assert!(matches!(
        p("c:\\windows\\")?.root,
        Node::Term(Term {
            test: Test::Text(Target::FullPath, _),
            ..
        })
    ));
    assert!(matches!(
        p("*.mp3")?.root,
        Node::Term(Term {
            test: Test::Text(Target::Name, Pattern::Re(_)),
            ..
        })
    ));
    assert_eq!(p("count:5 foo")?.limit, Some(5));
    assert!(p("content:abc").is_err_and(|e| e.0.contains("isn't supported")));
    assert!(p("size:huge").is_ok());
    assert!(p("regex:(").is_err());
    Ok(())
}

#[test]
fn globs() {
    let re = |g: &str| regex::Regex::new(&format!("(?i)^{}$", glob(g)));
    let Ok(star) = re("*.mp3") else { panic!() };
    assert!(star.is_match("Song.MP3") && !star.is_match("a\\b.mp3"));
    let Ok(deep) = re("**.mp3") else { panic!() };
    assert!(deep.is_match("a\\b.mp3"));
    let Ok(one) = re("a?c") else { panic!() };
    assert!(one.is_match("abc") && !one.is_match("ac"));
}
